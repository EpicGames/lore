// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_revision_tree_add` — add a batch of nodes in one call. An entry
//! parents onto an existing node or onto an earlier entry in the same batch,
//! so a whole subtree lands in a single atomic call. The checks and the apply
//! are shared with `lore_revision_tree_link_add`, whose entries are links
//! ([`NodeAdds`]).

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
use lore_base::types::BranchId;
use lore_base::types::Hash;
use lore_base::types::RepositoryId;
use lore_error_set::prelude::*;
use lore_macro::LoreArgs;
use lore_macro::ValidateText;
use lore_revision::event::LoreErrorCode;
use lore_revision::event::LoreEvent;
use lore_revision::event::revision_tree::LoreRevisionTreeAddCompleteEventData;
use lore_revision::file::stage::stage_queued_promoted_moves;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreNodeType;
use lore_revision::interface::LoreString;
use lore_revision::link::LinkError;
use lore_revision::link::LinkFlags;
use lore_revision::link::is_stale_row;
use lore_revision::link::refuse_link_cycle;
use lore_revision::link::refuse_link_into_holder;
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
use lore_revision::state::LinkPin;
use lore_revision::state::LinkReference;
use lore_revision::state::MAX_LINK_COUNT;
use lore_revision::state::MovesPermit;
use lore_revision::state::State;
use lore_revision::state::StateError;
use lore_revision::state::StateNodeChildrenIterator;
use lore_revision::subtask;
use lore_revision::util::path::RelativePath;
use lore_revision::util::symlink::MAX_SYMLINK_TEXT_BYTES;
use lore_revision::util::symlink::is_root_ignore_file_path;
use lore_revision::util::symlink::link_depth;
use lore_revision::util::symlink::validate_link_text;
use lore_storage::hash::hash_string;
use tokio::task::JoinSet;

use crate::call::armed;
use crate::call_delegation::dispatch_call;
use crate::interface::LoreEventCallback;
use crate::interface::LoreGlobalArgs;
use crate::revision_tree::call;
use crate::revision_tree::call::EntryFailure;
use crate::revision_tree::call::SettledMount;
use crate::revision_tree::call::cancel_entries;
use crate::revision_tree::call::emit_batch_complete;
use crate::revision_tree::call::refuse_changed_mounts;
use crate::revision_tree::call::revision_tree_call;
use crate::revision_tree::handle::LoreRevisionTree;
use crate::revision_tree::handle::RevisionTreeGuard;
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
    /// Content address `(hash, file_id context)` of the new node; for a link, the revision it pins
    /// and the linked repository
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

/// What the checks and the apply read of an entry of a call that adds nodes, its name borrowed
/// from the call's arguments.
#[lore_macro::test_pub]
#[derive(Clone, Copy)]
pub(crate) struct EntryView<'a> {
    pub(crate) entry_id: u64,
    pub(crate) parent_node_id: NodeID,
    /// The earlier entry whose new node is the parent where `parent_node_id` is the invalid-node
    /// sentinel; `None` for a call whose entries parent onto existing nodes only.
    pub(crate) parent_entry_index: Option<u32>,
    pub(crate) name: &'a str,
    pub(crate) kind: u32,
    pub(crate) mode: u16,
    pub(crate) size: u64,
    pub(crate) address: Address,
    /// The folder a link exposes, as a node id of the revision it pins.
    pub(crate) source_node_id: NodeID,
    /// The stored branch and link flags a link gives, which every mount of its repository then
    /// carries; `None` takes those of the tree's mounts of the repository, or none.
    pub(crate) stored: Option<(BranchId, u32)>,
}

/// The arguments of a call that adds nodes: `lore_revision_tree_add`, or
/// `lore_revision_tree_link_add`, whose entries are links. One implementation serves both, each
/// call passing in its entries as [`EntryView`]s.
#[lore_macro::test_pub]
pub(crate) trait NodeAdds: Send + Sync + 'static {
    type Entry;

    /// The entries of the batch, in order.
    fn entries(&self) -> &[Self::Entry];

    /// What the checks and the apply read of `entry`.
    fn view(entry: &Self::Entry) -> EntryView<'_>;
}

impl NodeAdds for LoreRevisionTreeAddArgs {
    type Entry = LoreRevisionTreeAddEntry;

    fn entries(&self) -> &[LoreRevisionTreeAddEntry] {
        self.entries.as_slice()
    }

    fn view(entry: &LoreRevisionTreeAddEntry) -> EntryView<'_> {
        EntryView {
            entry_id: entry.entry_id,
            parent_node_id: entry.parent_node_id,
            parent_entry_index: Some(entry.parent_entry_index),
            name: entry.name.as_str(),
            kind: entry.kind,
            mode: entry.mode,
            size: entry.size,
            address: entry.address,
            source_node_id: ROOT_NODE,
            stored: None,
        }
    }
}

#[lore_macro::test_pub]
#[error_set]
pub(crate) enum AddError {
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

/// Report every entry of `args` cancelled, for a cancel that came before the checks ended, and
/// fail the call with `Cancelled`, the count on its trace.
#[track_caller]
fn cancel_adds<A: NodeAdds>(args: &A) -> AddError {
    cancel_entries(
        args.entries(),
        |entry, code| emit_add_error(A::view(entry).entry_id, code),
        "node adds",
    )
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
    if kind == LoreNodeType::File as u32 || kind == LoreNodeType::SymbolicLink as u32 {
        // A versioned symbolic link is a file node whose mode's symbolic-link bit is set.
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
fn entry_name<A: NodeAdds>(args: &A, entry_index: usize) -> &str {
    A::view(&args.entries()[entry_index]).name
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

/// Reject the whole batch because the tree could not be read, as [`call::reject_internal`]
/// rejects it, on `entry_id`'s `ADD_COMPLETE`.
fn reject_internal(
    entry_id: u64,
    entry_index: usize,
    error: StateError,
    context: &str,
) -> AddError {
    call::reject_internal(
        |code| emit_add_error(entry_id, code),
        entry_index,
        error,
        context,
    )
}

/// Reject the whole batch for an entry whose link would take the link list past
/// [`MAX_LINK_COUNT`] links, as `Oversized`, the code a size bound fails with.
fn reject_link_count(entry_id: u64, entry_index: usize) -> AddError {
    emit_add_error(entry_id, LoreErrorCode::Oversized);
    AddError::from(Oversized {
        context: format!("entry {entry_index}: the link list holds at most {MAX_LINK_COUNT} links"),
    })
}

/// Reject the whole batch for an entry whose link pins or reaches a revision that cannot be read,
/// as [`call::reject_unreadable`] rejects it, on `entry_id`'s `ADD_COMPLETE`.
#[lore_macro::test_pub]
fn reject_unreadable(
    entry_id: u64,
    entry_index: usize,
    error: StateError,
    context: &str,
) -> AddError {
    call::reject_unreadable(
        |code| emit_add_error(entry_id, code),
        entry_index,
        error,
        context,
    )
}

/// Reject the whole batch for an entry whose link the link checks refused, as
/// [`call::reject_link`] rejects it, on `entry_id`'s `ADD_COMPLETE`.
#[lore_macro::test_pub]
fn reject_link(entry_id: u64, entry_index: usize, error: LinkError) -> AddError {
    call::reject_link(|code| emit_add_error(entry_id, code), entry_index, error)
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
/// chain and the chain's change count read together.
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

/// Check the fields of `entry`, entry `index`, that need no read of the tree: a caller id `ids`
/// holds for an earlier entry, the name, the kind and the mode. Answers the node flags of its kind.
fn check_entry_fields(
    entry: &EntryView<'_>,
    index: usize,
    ids: &mut HashSet<u64>,
) -> Result<NodeFlags, AddError> {
    let entry_id = entry.entry_id;
    if entry_id != 0 && !ids.insert(entry_id) {
        return Err(reject(entry_id, index, "two entries share one caller id"));
    }
    if entry.name.is_empty() {
        return Err(reject(entry_id, index, "name must not be empty"));
    }
    if let Err(error) = validate_node_name_for_store(entry.name) {
        return Err(reject_name(entry_id, index, error));
    }
    let Some(flags) = node_flags_for_kind(entry.kind) else {
        return Err(reject(entry_id, index, "kind is not a supported node type"));
    };
    if entry.mode & NodeFileMode::RESERVED != 0 {
        return Err(reject(entry_id, index, "mode sets a bit reserved for Lore"));
    }
    Ok(flags)
}

/// The apply plan of a batch: every entry, validated, and the plan of its link entries, which only
/// a batch with a link entry has.
#[lore_macro::test_pub]
struct Plan {
    entries: Vec<Planned>,
    links: Option<Box<LinkPlan>>,
}

/// Check every entry against the tree and against the rest of the batch,
/// producing the apply plan. Mutates nothing; the first invalid entry rejects
/// the batch. Names are held to the rules the name table applies on write, so a
/// name it would refuse fails here rather than part-way through the apply phase
/// with earlier nodes already created. The link entries are then checked as
/// [`plan_links`] says.
///
/// An existing parent is checked once per batch. Its names are looked up
/// directly for the first entry that lands under it and, from the second entry
/// on, against a snapshot collected in a single chain walk — so a batch filling
/// one directory walks it once instead of once per entry, while a batch touching
/// many parents once each never walks at all.
///
/// An entry is read through its view ([`NodeAdds::view`]) where the checks need it rather than
/// held across the parent's reads, which would make every add's future larger by the view's size.
///
/// Checks `cancellation` before each entry and before each child of a walk, and at
/// a cancel reports every entry cancelled and fails with `Cancelled`.
#[lore_macro::test_pub]
async fn plan_entries<A: NodeAdds>(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    args: &A,
    cancellation: &CancellationCheck,
) -> Result<Plan, AddError> {
    let entries = args.entries();
    let mut existing: HashMap<NodeID, Option<ChildNames>> = HashMap::new();
    let mut planned: Vec<Planned> = Vec::with_capacity(entries.len());
    let mut taken: HashSet<(ParentRef, u64)> = HashSet::with_capacity(entries.len());
    let mut ids: HashSet<u64> = HashSet::with_capacity(entries.len());
    let mut links: Vec<usize> = Vec::new();
    // Each entry's path, built as the batch is planned; parents always precede their entries.
    let mut entry_paths: Vec<RelativePath> = Vec::with_capacity(entries.len());

    for (index, item) in entries.iter().enumerate() {
        if cancellation.check().is_err() {
            return Err(cancel_adds(args));
        }
        let EntryView {
            entry_id,
            parent_node_id,
            parent_entry_index,
            name,
            ..
        } = A::view(item);
        let flags = check_entry_fields(&A::view(item), index, &mut ids)?;

        let parent = if parent_node_id == INVALID_NODE
            && let Some(target) = parent_entry_index
        {
            let target = target as usize;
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
                            return Err(cancel_adds(args));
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

        let entry_path = match parent {
            ParentRef::Existing(parent_node_id) => {
                let parent_path = state
                    .node_path(context.clone(), parent_node_id)
                    .await
                    .unwrap_or_default();
                if parent_path.is_empty() {
                    name.parse().unwrap_or_default()
                } else {
                    format!("{parent_path}/{name}").parse().unwrap_or_default()
                }
            }
            ParentRef::Entry(target) => entry_paths[target].join(name),
        };

        // A versioned symbolic link's text is read at the call and validated at the node's path:
        // an entry whose text is invalid there fails with INVALID_ARGUMENTS.
        let view = A::view(item);
        let is_symlink = view.kind == LoreNodeType::SymbolicLink as u32;
        if is_symlink {
            if is_root_ignore_file_path(&entry_path) {
                return Err(reject(
                    entry_id,
                    index,
                    "a symbolic link cannot sit at the root ignore file's path",
                ));
            }
            let text = lore_revision::immutable::read(
                context.clone(),
                view.address,
                Some(0..MAX_SYMLINK_TEXT_BYTES + 1),
                lore_revision::immutable::read_options_from_repository(context),
            )
            .await;
            let valid = match text {
                Ok(text)
                    if text.len() <= MAX_SYMLINK_TEXT_BYTES && text.len() as u64 == view.size =>
                {
                    match std::str::from_utf8(&text) {
                        Ok(text) => validate_link_text(text, link_depth(&entry_path)).is_ok(),
                        Err(_) => false,
                    }
                }
                _ => false,
            };
            if !valid {
                return Err(reject(
                    entry_id,
                    index,
                    "the symbolic link's target text is invalid at its path",
                ));
            }
        }
        entry_paths.push(entry_path);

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
                        return Err(cancel_adds(args));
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

        let EntryView {
            mut mode,
            size,
            address,
            source_node_id,
            ..
        } = A::view(item);
        if is_symlink {
            mode |= NodeFileMode::SYMBOLIC_LINK;
        }
        let (size, address) = fields_for_kind(flags, size, address);
        let address = if restore.is_some() {
            address
        } else {
            with_generated_file_id(flags, address)
        };

        let child = if flags.contains(NodeFlags::Link) {
            links.push(index);
            source_node_id
        } else {
            ROOT_NODE
        };
        planned.push(Planned {
            entry_id,
            entry_index: index,
            parent,
            restore,
            node: Node {
                flags: flags.bits(),
                mode,
                size,
                address,
                name_hash,
                child,
                ..Default::default()
            },
        });
    }

    let links = if links.is_empty() {
        None
    } else {
        Some(
            Box::pin(plan_links(
                state,
                context,
                args,
                &planned,
                &links,
                cancellation,
            ))
            .await?,
        )
    };
    Ok(Plan {
        entries: planned,
        links,
    })
}

/// The link entries of a batch, as the checks settled them.
struct LinkPlan {
    /// Each link entry, in batch order.
    links: Vec<PlannedLink>,
    /// Each linked repository the link entries reach, with the tree's mounts of it.
    repositories: Vec<SettledRepository>,
}

/// The row a link entry registers in the link list, as the checks settled it: the entry, the
/// stored branch and link flags every mount of its repository carries, and the index of its
/// repository in [`LinkPlan::repositories`]. The repository, the revision it pins and the folder it
/// exposes are in the entry's planned node.
#[derive(Clone, Copy)]
struct PlannedLink {
    index: usize,
    branch: BranchId,
    flags: u32,
    pin: usize,
}

/// A linked repository a batch links, and the tree's live mounts of it, in the order of the link
/// list, as the checks read them.
struct SettledRepository {
    repository: RepositoryId,
    mounts: Vec<SettledMount>,
}

/// The pin of a linked repository a batch reaches, which every mount of it shares: that of the
/// first of the tree's mounts of it, which it holds as the checks read them, else that of the first
/// entry of the batch reaching it. The revision it pins is read once for the batch, through
/// `context`.
struct RepositoryPin {
    revision: Hash,
    branch: BranchId,
    flags: u32,
    settled: SettledRepository,
    context: Arc<RepositoryContext>,
    state: Arc<State>,
}

/// Check the link entries of the batch, `links`, indices of `planned`, against the tree's link
/// list and against each other, and settle the row each registers, and the tree's mounts of each
/// linked repository, against which the links are checked again before they are added
/// ([`add_links`]). Mutates nothing; the first invalid entry rejects the batch.
///
/// The link list is read once, and each linked repository's pin is settled once, by the first
/// entry reaching it ([`repository_pin`]), one repository after another, so a rejection names the
/// first link entry of the batch that breaks a rule. An entry's revision must equal its
/// repository's pin, and the stored branch and link flags it gives, where it gives them, the pin's
/// too; an entry giving none takes the pin's. Rejected are also a repository or a revision of
/// zero, link flags holding a bit that is not a link flag, a link list it would take past
/// [`MAX_LINK_COUNT`] links, and a source node that is not a folder of the pinned revision.
///
/// Boxed by [`plan_entries`], so only a batch with a link entry builds its future. Checks
/// `cancellation` before each entry, before each link node [`repository_pin`] reads and before
/// each source node [`refuse_source_not_folder`] checks, and at a cancel, or a read that answers
/// `Cancelled`, reports every entry cancelled and fails with `Cancelled`.
async fn plan_links<A: NodeAdds>(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    args: &A,
    planned: &[Planned],
    links: &[usize],
    cancellation: &CancellationCheck,
) -> Result<Box<LinkPlan>, AddError> {
    let entries = args.entries();
    let rows = match state.link_list(context.clone()).await {
        Ok(rows) => rows,
        Err(error) if error.is_cancelled() => return Err(cancel_adds(args)),
        Err(error) => {
            let first = links[0];
            return Err(reject_internal(
                planned[first].entry_id,
                first,
                error,
                "read the link list",
            ));
        }
    };
    let mut pins: Vec<RepositoryPin> = Vec::new();
    let mut by_repository: HashMap<RepositoryId, usize> = HashMap::new();
    let mut settled = Vec::with_capacity(links.len());
    for (count, &index) in links.iter().enumerate() {
        if cancellation.check().is_err() {
            return Err(cancel_adds(args));
        }
        let entry = A::view(&entries[index]);
        refuse_link_fields(entry, index, rows.len() + count)?;
        let repository = RepositoryId::from(entry.address.context);
        let pin = if let Some(&pin) = by_repository.get(&repository) {
            pin
        } else {
            match repository_pin(
                state,
                context,
                &rows,
                repository,
                entry,
                index,
                cancellation,
            )
            .await
            {
                Ok(pin) => pins.push(pin),
                Err(error) if error.is_cancelled() => return Err(cancel_adds(args)),
                Err(error) => return Err(error),
            }
            by_repository.insert(repository, pins.len() - 1);
            pins.len() - 1
        };
        refuse_other_pin(entry, index, &pins[pin])?;
        match refuse_source_not_folder(entry, index, &pins[pin], cancellation).await {
            Ok(()) => {}
            Err(error) if error.is_cancelled() => return Err(cancel_adds(args)),
            Err(error) => return Err(error),
        }
        settled.push(PlannedLink {
            index,
            branch: pins[pin].branch,
            flags: pins[pin].flags,
            pin,
        });
    }
    Ok(Box::new(LinkPlan {
        links: settled,
        repositories: pins.into_iter().map(|pin| pin.settled).collect(),
    }))
}

/// Refuses link entry `entry`, entry `index`, where its link flags hold a bit that is not a link
/// flag, where it names the zero repository or pins the zero revision, and where the link list,
/// holding `held` links before it, has no room for it.
fn refuse_link_fields(entry: EntryView<'_>, index: usize, held: usize) -> Result<(), AddError> {
    if let Some((_, flags)) = entry.stored
        && LinkFlags::from_bits(flags).is_none()
    {
        return Err(reject(
            entry.entry_id,
            index,
            "flags hold a bit that is not a link flag",
        ));
    }
    if entry.address.context.is_zero() {
        return Err(reject(
            entry.entry_id,
            index,
            "the link names no repository",
        ));
    }
    if entry.address.hash.is_zero() {
        return Err(reject(entry.entry_id, index, "the link pins no revision"));
    }
    if held >= MAX_LINK_COUNT {
        return Err(reject_link_count(entry.entry_id, index));
    }
    Ok(())
}

/// Refuses link entry `entry`, entry `index`, where it pins another revision than `pin`, the pin
/// of its repository, or gives another branch or other link flags.
fn refuse_other_pin(
    entry: EntryView<'_>,
    index: usize,
    pin: &RepositoryPin,
) -> Result<(), AddError> {
    let mounted = !pin.settled.mounts.is_empty();
    let reason = if entry.address.hash != pin.revision {
        if mounted {
            "the tree mounts the linked repository at another revision"
        } else {
            "another entry pins the linked repository at another revision"
        }
    } else if entry
        .stored
        .is_some_and(|stored| stored != (pin.branch, pin.flags))
    {
        if mounted {
            "the tree mounts the linked repository on another branch or with other flags"
        } else {
            "another entry links the repository on another branch or with other flags"
        }
    } else {
        return Ok(());
    };
    Err(reject(entry.entry_id, index, reason))
}

/// Refuses link entry `entry`, entry `index`, where its source node is not a folder of the revision
/// `pin` read. Checks `cancellation` first, and answers `Cancelled` at a cancel, or where the read
/// of the source node answers it, reporting no entry.
async fn refuse_source_not_folder(
    entry: EntryView<'_>,
    index: usize,
    pin: &RepositoryPin,
    cancellation: &CancellationCheck,
) -> Result<(), AddError> {
    cancellation.check()?;
    match pin
        .state
        .holds_node(&pin.context, entry.source_node_id, LoreNodeType::Directory)
        .await
    {
        Ok(true) => Ok(()),
        Ok(false) => Err(reject(
            entry.entry_id,
            index,
            "the source node is not a folder of the pinned revision",
        )),
        Err(error) => Err(reject_unreadable(
            entry.entry_id,
            index,
            error,
            "read the source node in the pinned revision",
        )),
    }
}

/// The pin of `repository`, which `entry`, entry `index`, is the first of the batch to link: that
/// of the tree's first mount of it among `rows`, the tree's link list, else the entry's own, with
/// every mount of it the tree holds. Reads the revision pinned, and refuses a link into the tree's
/// own repository, a revision that cannot be read, and, where the tree mounts the repository
/// nowhere yet, a link that would close a cycle ([`refuse_link_cycle`]). Whether the entry pins
/// that revision is checked as for every entry ([`refuse_other_pin`]). Checks `cancellation` before
/// each link node of the repository it reads, and answers `Cancelled` at a cancel, or where a read
/// answers it, reporting no entry.
async fn repository_pin(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    rows: &[LinkReference],
    repository: RepositoryId,
    entry: EntryView<'_>,
    index: usize,
    cancellation: &CancellationCheck,
) -> Result<RepositoryPin, AddError> {
    let entry_id = entry.entry_id;
    let link = context.to_link_context(repository).await;
    let holders = [context.id];
    if let Err(error) = refuse_link_into_holder(&link, &holders, entry.name).await {
        return Err(reject_link(entry_id, index, error));
    }
    let mut mounts = Vec::new();
    for row in rows.iter().filter(|row| row.repository() == repository) {
        cancellation.check()?;
        match state.node(context.clone(), row.local_node()).await {
            Ok(node) if !is_stale_row(row, &node) => mounts.push(SettledMount::new(row, &node)),
            Ok(_) => {}
            Err(error) => {
                return Err(reject_internal(entry_id, index, error, "read a link node"));
            }
        }
    }
    let mounted = mounts.first().map(|mount| mount.row);
    let revision = mounted.map_or(entry.address.hash, |row| row.signature());
    let linked = match State::deserialize(link.clone(), revision).await {
        Ok(linked) => linked,
        Err(error) => {
            return Err(reject_unreadable(
                entry_id,
                index,
                error,
                "read the revision the link pins",
            ));
        }
    };
    if mounted.is_none()
        && let Err(error) = refuse_link_cycle(&link, &linked, &holders, entry.name).await
    {
        return Err(reject_link(entry_id, index, error));
    }
    let (branch, flags) = match mounted {
        Some(row) => (row.branch(), row.flags()),
        None => entry.stored.unwrap_or_default(),
    };
    Ok(RepositoryPin {
        revision,
        branch,
        flags,
        settled: SettledRepository { repository, mounts },
        context: link,
        state: linked,
    })
}

/// Group the entries by their depth in the batch forest: level zero holds every
/// entry hanging off a node that already exists, and each later level hangs off
/// the one before it.
///
/// Parent references only ever point backwards, so one forward pass settles every
/// depth, and the levels partition the batch but for its links — each other entry
/// appears in exactly one. A link is a leaf, and is added after every level
/// ([`apply_links`]).
fn entry_levels(planned: &[Planned]) -> Vec<Vec<usize>> {
    let mut depths = vec![0usize; planned.len()];
    let mut levels: Vec<Vec<usize>> = Vec::new();
    for (index, item) in planned.iter().enumerate() {
        if item.node.is_link() {
            continue;
        }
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
        if let Some(parent) = live_parent(planned, created, failures, index) {
            wave.push((index, parent));
        }
    }
    wave
}

/// The resolved parent of entry `index`, or `None` where it resolves to the invalid node, its
/// parent entry having failed: the entry is then reported, failing as its parent did.
fn live_parent(
    planned: &[Planned],
    created: &[NodeID],
    failures: &mut Failures,
    index: usize,
) -> Option<NodeID> {
    let parent = resolve_parent(planned[index].parent, created);
    if parent != INVALID_NODE {
        return Some(parent);
    }
    let failure = match planned[index].parent {
        ParentRef::Entry(parent_index) => failures.of(parent_index),
        ParentRef::Existing(_) => EntryFailure::INTERNAL,
    };
    emit_add_error(planned[index].entry_id, failure.code());
    failures.note(index, failure);
    None
}

/// Report each entry of `indices`, which did not start, failed as `failure`.
fn fail_entries(
    planned: &[Planned],
    failures: &mut Failures,
    indices: impl IntoIterator<Item = usize>,
    failure: EntryFailure,
) {
    for index in indices {
        emit_add_error(planned[index].entry_id, failure.code());
        failures.note(index, failure);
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
async fn apply_wave<A: NodeAdds>(
    args: &Arc<A>,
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
                        let name = entry_name(&*args, item.entry_index);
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

/// Add the link entries of the batch, those of `links`, whose parents exist by now or failed, in a
/// task of their own the call waits for ([`add_links`]), so a call dropped part way still registers
/// the row of each link it added. The task holds a share of the call's claim and a guard of its own
/// on the handle, so a commit and a close wait for it.
///
/// Records each added or restored node in `created` and each failure in `failures`, and returns
/// how many landed; every entry reports its own outcome once the task has ended, an entry whose
/// parent entry failed as its parent did. Checks `cancellation` before it starts the task, and at a
/// cancel reports every entry cancelled. A handle closed meanwhile fails every entry, and a task
/// that ends without a result fails the call, as [`Failures::lost`] notes.
///
/// Boxed by [`apply_plan`], so only a batch with a link entry builds its future.
async fn apply_links<A: NodeAdds>(
    args: &Arc<A>,
    planned: &Arc<Vec<Planned>>,
    links: LinkPlan,
    internal: &Arc<RevisionTreeInternal>,
    claim: &SharedClaim,
    cancellation: &CancellationCheck,
    (created, failures): (&mut [NodeID], &mut Failures),
) -> usize {
    let LinkPlan {
        links,
        repositories,
    } = links;
    let mut wave: Vec<(PlannedLink, NodeID)> = Vec::with_capacity(links.len());
    for link in links {
        if let Some(parent) = live_parent(planned, created, failures, link.index) {
            wave.push((link, parent));
        }
    }
    if wave.is_empty() {
        return 0;
    }
    if cancellation.check().is_err() {
        let indices = wave.iter().map(|(link, _)| link.index);
        fail_entries(planned, failures, indices, EntryFailure::CANCELLED);
        return 0;
    }
    let Some(guard) = RevisionTreeGuard::join(internal.clone()) else {
        let indices = wave.iter().map(|(link, _)| link.index);
        fail_entries(planned, failures, indices, EntryFailure::INTERNAL);
        return 0;
    };
    let work = LinkWork {
        args: args.clone(),
        planned: planned.clone(),
        wave,
        repositories,
        context: internal.repository_context.clone(),
        cancellation: cancellation.clone(),
    };
    let Ok(outcomes) = lore_spawn!(subtask!(add_links(claim.clone(), guard, work))).await else {
        failures.lost();
        return 0;
    };
    let mut applied = 0;
    for (index, outcome) in outcomes {
        match outcome {
            Ok(node_id) => {
                emit_add_complete(planned[index].entry_id, node_id, LoreErrorCode::None);
                created[index] = node_id;
                applied += 1;
            }
            Err(failure) => {
                emit_add_error(planned[index].entry_id, failure.code());
                failures.note(index, failure);
            }
        }
    }
    applied
}

/// What the task adding the links of a batch works on ([`add_links`]): the batch and its plan, the
/// link entries to add, each with its resolved parent, the linked repositories they reach with the
/// mounts the checks read, and the call's context and cancellation.
struct LinkWork<A> {
    args: Arc<A>,
    planned: Arc<Vec<Planned>>,
    wave: Vec<(PlannedLink, NodeID)>,
    repositories: Vec<SettledRepository>,
    context: Arc<RepositoryContext>,
    cancellation: CancellationCheck,
}

/// Add the links of `work`, one after another under the State's moves permit, and register the
/// rows of those added in one edit before the permit is given back ([`State::link_register`]),
/// answering each entry's outcome. A C API delete takes the rows of the links it removes out of
/// the link list under the same permit, so it finds each link with its row or neither. An entry
/// restoring a link node staged for deletion restores it with its new target ([`restore_link`]).
/// The links go one after another rather than over tasks as [`apply_wave`] spreads other entries:
/// allocating a node slot is serialized per tree, so tasks would buy little beside the permit.
///
/// The link list is read again once the permit is taken, before any link is added, and the
/// entries of a repository whose live mounts there are not those the checks read fail with
/// `SlowDown`, those of a repository with a link node that cannot be read with the read's code
/// ([`changed_repositories`]). A link list that cannot be read fails every entry.
///
/// A link list the edit cannot write fails every entry whose node it added or restored, the node
/// staying in the tree without its row. A restore that lands and then fails while it marks the
/// folders above the link changed, such as on a slow-down or a block that cannot be read, fails its
/// entry and leaves the link in the tree without its row too, pinning the new revision and keeping
/// the node id of the folder it exposed before, read in the revision it now pins
/// ([`restore_link`]). The permit's wait ends at a cancel, which fails every entry as
/// cancelled; `cancellation` is checked before each entry, and once cancelled no further entry
/// starts and the rest are cancelled, the rows of those added still registered. `claim`, the
/// call's share of the handle's tree, and `guard`, which keeps a close waiting, are held to the
/// end.
async fn add_links<A: NodeAdds>(
    claim: SharedClaim,
    guard: RevisionTreeGuard,
    work: LinkWork<A>,
) -> Vec<(usize, Result<NodeID, EntryFailure>)> {
    let LinkWork {
        args,
        planned,
        wave,
        repositories,
        context,
        cancellation,
    } = work;
    let state: &State = claim.state();
    let permit = match unless_cancelled(state.moves_permit()).await {
        Ok(Ok(permit)) => permit,
        Ok(Err(error)) => return every_link(&wave, EntryFailure::of(&error)),
        Err(_) => return every_link(&wave, EntryFailure::CANCELLED),
    };
    let changed = match changed_repositories(state, &context, &repositories).await {
        Ok(changed) => changed,
        Err(error) => return every_link(&wave, EntryFailure::of(&error)),
    };
    let mut outcomes = Vec::with_capacity(wave.len());
    let mut rows: Vec<LinkReference> = Vec::with_capacity(wave.len());
    let mut stopped = false;
    for (link, parent) in &wave {
        let item = &planned[link.index];
        stopped = stopped || cancellation.check().is_err();
        if stopped {
            outcomes.push((link.index, Err(EntryFailure::CANCELLED)));
            continue;
        }
        if changed[link.pin].failed() {
            outcomes.push((link.index, Err(changed[link.pin])));
            continue;
        }
        match add_link(&*args, item, *parent, state, &context, &permit).await {
            Ok(node_id) => {
                rows.push(link_row(item, link, node_id));
                outcomes.push((link.index, Ok(node_id)));
            }
            Err(error) => outcomes.push((link.index, Err(EntryFailure::of(&error)))),
        }
    }
    if !rows.is_empty()
        && let Err(error) = state.link_register(context, &rows).await
    {
        let failure = EntryFailure::of(&error);
        for (_, outcome) in &mut outcomes {
            if outcome.is_ok() {
                *outcome = Err(failure);
            }
        }
    }
    drop(permit);
    drop(guard);
    outcomes
}

/// How the links of each of `repositories` fail, for a caller holding the moves permit, reading the
/// link list once: `SlowDown` where the tree's live mounts of the repository are not those the
/// checks read ([`refuse_changed_mounts`]), the code of a link node that cannot be read, and none
/// otherwise. Fails where the link list cannot be read.
async fn changed_repositories(
    state: &State,
    context: &Arc<RepositoryContext>,
    repositories: &[SettledRepository],
) -> Result<Vec<EntryFailure>, StateError> {
    let listed = state.link_list(context.clone()).await?;
    let mut changed = vec![EntryFailure::NONE; repositories.len()];
    for (settled, failure) in repositories.iter().zip(&mut changed) {
        let mounts = settled.mounts.iter();
        if let Err(error) =
            refuse_changed_mounts(state, context, settled.repository, mounts, &listed).await
        {
            *failure = EntryFailure::of(&error);
        }
    }
    Ok(changed)
}

/// Each link entry of `wave` failed as `failure`.
fn every_link(
    wave: &[(PlannedLink, NodeID)],
    failure: EntryFailure,
) -> Vec<(usize, Result<NodeID, EntryFailure>)> {
    wave.iter()
        .map(|(link, _)| (link.index, Err(failure)))
        .collect()
}

/// Add the link node of `item`, a planned link entry, under `parent`, or restore the node staged
/// for deletion it names ([`restore_link`]), for a caller holding `permit`, answering its node id.
async fn add_link<A: NodeAdds>(
    args: &A,
    item: &Planned,
    parent: NodeID,
    state: &State,
    context: &Arc<RepositoryContext>,
    permit: &MovesPermit<'_>,
) -> Result<NodeID, StateError> {
    match item.restore {
        Some(node_id) => restore_link(state, context, node_id, &item.node, permit)
            .await
            .map(|()| node_id),
        None => {
            state
                .node_add_staged(
                    context.clone(),
                    parent,
                    item.node,
                    entry_name(args, item.entry_index),
                )
                .await
        }
    }
}

/// The row of the link list registering `node_id`, the link node of `item`, a planned link entry,
/// as `link` settled it.
fn link_row(item: &Planned, link: &PlannedLink, node_id: NodeID) -> LinkReference {
    let address = item.node.address;
    LinkReference::new(
        RepositoryId::from(address.context),
        link.branch,
        address.hash,
        node_id,
        link.flags,
    )
}

/// Restore `node_id`, a link node staged for deletion, as `node`, its planned record, describes it,
/// for a caller holding `permit`: the node with its new address first, then the folder it exposes,
/// so it comes back with its whole target. A restore refused, such as of a node another call
/// restored first, changes nothing.
async fn restore_link(
    state: &State,
    context: &Arc<RepositoryContext>,
    node_id: NodeID,
    node: &Node,
    permit: &MovesPermit<'_>,
) -> Result<(), StateError> {
    let content = Content {
        mode: node.mode,
        size: node.size,
        address: node.address,
    };
    state
        .node_restore_holding(context, node_id, &content, permit)
        .await?;
    state
        .node_set_link_target(
            context,
            node_id,
            LinkPin::Whole {
                address: node.address,
                child: node.child,
            },
        )
        .await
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
/// The link entries are added after every level ([`apply_links`]).
///
/// Checks `cancellation` before each level, and the wave tasks before each entry.
/// At a cancel no further entry starts: each entry that did not start is reported
/// cancelled, as is each entry below one. The call then stages the moves queued on
/// the tree, by its entries' climbs or another call's. This takes no cancel and is
/// bounded by the wait for the moves permit, the directories queued and the nodes
/// below them. The call fails with `Cancelled`, with `Internal` where the staging
/// failed and no entry failed otherwise, or with the call's error for an entry that
/// failed otherwise, `SlowDown` or `Internal`.
#[lore_macro::test_pub]
async fn apply_plan<A: NodeAdds>(
    args: Arc<A>,
    internal: &Arc<RevisionTreeInternal>,
    claim: SharedClaim,
    context: Arc<RepositoryContext>,
    cancellation: &CancellationCheck,
    plan: Plan,
) -> Result<(), AddError> {
    let Plan {
        entries: planned,
        links,
    } = plan;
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
                let indices = wave.iter().map(|&(index, _)| index);
                fail_entries(&planned, &mut failures, indices, EntryFailure::CANCELLED);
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
    if let Some(links) = links {
        applied += Box::pin(apply_links(
            &args,
            &planned,
            *links,
            internal,
            &claim,
            cancellation,
            (&mut created, &mut failures),
        ))
        .await;
    }
    let staged = {
        let _no_cancel = no_cancel();
        stage_queued_promoted_moves(&context, claim.state()).await
    };
    failures
        .strongest
        .batch_outcome(applied, total, staged, "node adds")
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
/// and no address, and a link stores no size.
///
/// A `LINK` entry adds the link node and its row in the tree's link list together,
/// so the commit records the link. The link exposes the whole linked repository.
/// Where the tree already mounts the repository, the link takes the branch and link
/// flags of those mounts, and the entry must pin their revision; elsewhere it
/// follows the branch of the revision holding it and carries no link flags. Entries
/// linking one repository must pin one revision. The checks read the revision each
/// linked repository is pinned at, once per batch, and reject, besides, a link
/// naming the zero repository or pinning the zero revision, a link pinning a
/// revision the store does not hold, a link the link list has no room for, as
/// `OVERSIZED`, and a link into the tree's own repository. Where the tree mounts
/// the linked repository nowhere yet, they also reject a link reaching through
/// links a revision the store does not hold or one that links the tree's repository
/// ([`plan_links`]). The checks do not compare a link's repository with the
/// repository of the revision it pins: the local store finds a revision by its hash
/// alone, so a link pinning a revision of another repository passes them where the
/// local store holds that revision. A link entry whose name a link staged for
/// deletion holds restores that link with its new target and registers its row as
/// for a new link. The links are added after the other entries, under the tree's
/// moves permit, in a task the call waits for, so a call dropped part way still
/// registers the row of each link it added ([`apply_links`]).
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
/// Where the tree's mounts of a linked repository, or the row or pin of one, are no longer those
/// the checks read once the call holds the moves permit, as after another call adds, deletes or
/// restores a mount or moves its pin, the link entries of that repository fail with `SlowDown`
/// before any link of the batch is added ([`add_links`]).
///
/// Concurrency across parents covers initializing and publishing a node, not
/// allocating its slot: slot allocation is serialized per loaded tree, so a
/// large batch allocates one node at a time however its parents are spread.
///
/// A cancel stops the call while it waits for a commit on the handle, before it checks the next
/// entry or the next child of a parent it reads, before it reads the next link node of the tree
/// mounting a repository a link entry links, before it checks the folder a link exposes, while it
/// waits for the moves permit to add its links, and before the next level or entry it would start.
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

/// Plan and apply one batch of `lore_revision_tree_add` or `lore_revision_tree_link_add`. Split
/// out of the dispatcher closure so the batch terminal fires on every path the batch can take,
/// including an early return.
pub(crate) async fn add_batch<A: NodeAdds>(
    internal: Arc<RevisionTreeInternal>,
    args: A,
) -> Result<(), AddError> {
    let args = Arc::new(args);
    if args.entries().is_empty() {
        return Ok(());
    }
    let context = internal.repository_context.clone();
    let Ok(claim) = unless_cancelled(internal.claim_shared()).await else {
        return Err(cancel_adds(&*args));
    };
    let cancellation = CancellationCheck::current();
    let plan = plan_entries(claim.state(), &context, &*args, &cancellation).await?;
    apply_plan(args.clone(), &internal, claim, context, &cancellation, plan).await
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
