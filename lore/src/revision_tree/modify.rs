// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_revision_tree_modify` — rewrite a batch of file nodes' `mode`, `size`
//! and `address` in place, and move the pin of the linked repository of each
//! link node an entry names. File entries name nodes that already exist and
//! touch no parent or sibling chain, so they apply concurrently with no
//! sequential phase. The checks and the apply are shared with
//! `lore_revision_tree_link_update`, whose entries name links
//! ([`NodeModifies`]).

use std::collections::HashMap;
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
use lore_base::types::BranchId;
use lore_base::types::Hash;
use lore_base::types::RepositoryId;
use lore_error_set::prelude::*;
use lore_macro::LoreArgs;
use lore_macro::ValidateText;
use lore_revision::event::LoreErrorCode;
use lore_revision::event::LoreEvent;
use lore_revision::event::revision_tree::LoreRevisionTreeModifyCompleteEventData;
use lore_revision::file::stage::stage_queued_promoted_moves;
use lore_revision::interface::LoreArray;
use lore_revision::link::LinkFlags;
use lore_revision::link::is_stale_row;
use lore_revision::link::read_mount_repin;
use lore_revision::link::refuse_link_cycle;
use lore_revision::link::refuse_link_into_holder;
use lore_revision::node::INVALID_NODE;
use lore_revision::node::NodeFileMode;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::Content;
use lore_revision::state::LinkPin;
use lore_revision::state::LinkReference;
use lore_revision::state::Mark;
use lore_revision::state::State;
use lore_revision::state::StateError;
use lore_revision::subtask;
use lore_revision::util::path::RelativePath;
use lore_revision::util::symlink::MAX_SYMLINK_TEXT_BYTES;
use lore_revision::util::symlink::is_root_ignore_file_path;
use lore_revision::util::symlink::link_depth;
use lore_revision::util::symlink::validate_link_text;
use tokio::task::JoinSet;

use crate::call::armed;
use crate::call_delegation::dispatch_call;
use crate::interface::LoreEventCallback;
use crate::interface::LoreGlobalArgs;
use crate::revision_tree::call::EntryFailure;
use crate::revision_tree::call::SettledMount;
use crate::revision_tree::call::cancel_entries;
use crate::revision_tree::call::emit_batch_complete;
use crate::revision_tree::call::refuse_changed_mounts;
use crate::revision_tree::call::reject_internal;
use crate::revision_tree::call::reject_link;
use crate::revision_tree::call::reject_unreadable;
use crate::revision_tree::call::revision_tree_call;
use crate::revision_tree::handle::LoreRevisionTree;
use crate::revision_tree::handle::RevisionTreeGuard;
use crate::revision_tree::handle::RevisionTreeInternal;
use crate::revision_tree::handle::SharedClaim;

/// One node to rewrite. The node must already exist and be a file or a link.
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
    /// Caller-chosen id echoed back as `entry_id` on this entry's
    /// `LORE_EVENT_REVISION_TREE_MODIFY_COMPLETE`
    pub entry_id: u64,
    /// File or link node to rewrite; any other node is rejected
    pub node_id: NodeID,
    /// New mode of a file. Bits 0 to 12 hold the caller's mode, such as POSIX permission bits, of
    /// which Lore reads bit 0 as the executable bit. Bits 13 to 15 are reserved for Lore, and the
    /// node keeps its own: an entry setting any of them is rejected with
    /// `LORE_ERROR_CODE_INVALID_ARGUMENTS`. A link keeps its mode
    pub mode: u16,
    /// New content size in bytes of a file; a link stores none
    pub size: u64,
    /// New content address of a file; a zero `context` preserves the node's file id. For a link,
    /// the revision of the linked repository it moves to, with a `context` of zero or the linked
    /// repository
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
    /// Caller-chosen id echoed back as `batch_id` on `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE`
    pub batch_id: u64,
    /// Loaded revision-tree handle to mutate
    pub handle: LoreRevisionTree,
    /// Nodes to rewrite; each emits its own `LORE_EVENT_REVISION_TREE_MODIFY_COMPLETE`
    pub entries: LoreArray<LoreRevisionTreeModifyEntry>,
}

/// What the checks read of an entry of a call that modifies nodes.
#[derive(Clone, Copy)]
pub(crate) struct ModifyView {
    pub(crate) entry_id: u64,
    pub(crate) node_id: NodeID,
    pub(crate) mode: u16,
    pub(crate) size: u64,
    pub(crate) address: Address,
    /// The stored branch and link flags the entry sets on every mount of the linked repository of
    /// the link it names, which only a link has; `None` keeps each mount's.
    pub(crate) stored: Option<(BranchId, u32)>,
}

/// The arguments of a call that modifies nodes: `lore_revision_tree_modify`, or
/// `lore_revision_tree_link_update`, whose entries name links. One implementation serves both,
/// each call passing in its entries as [`ModifyView`]s.
pub(crate) trait NodeModifies {
    type Entry;

    /// The entries of the batch, in order.
    fn entries(&self) -> &[Self::Entry];

    /// What the checks read of `entry`.
    fn view(entry: &Self::Entry) -> ModifyView;
}

impl NodeModifies for LoreRevisionTreeModifyArgs {
    type Entry = LoreRevisionTreeModifyEntry;

    fn entries(&self) -> &[LoreRevisionTreeModifyEntry] {
        self.entries.as_slice()
    }

    fn view(entry: &LoreRevisionTreeModifyEntry) -> ModifyView {
        ModifyView {
            entry_id: entry.entry_id,
            node_id: entry.node_id,
            mode: entry.mode,
            size: entry.size,
            address: entry.address,
            stored: None,
        }
    }
}

#[lore_macro::test_pub]
#[error_set]
pub(crate) enum ModifyError {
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

/// Report every entry of `args` cancelled, for a cancel that came before the checks ended, and
/// fail the call with `Cancelled`, the count on its trace.
#[track_caller]
fn cancel_modifies<A: NodeModifies>(args: &A) -> ModifyError {
    cancel_entries(
        args.entries(),
        |entry, code| emit_modify_error(A::view(entry).entry_id, code),
        "node modifies",
    )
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

/// A validated entry: a file entry ready to apply, or a link entry, whose pin move [`plan_pins`]
/// checks.
#[lore_macro::test_pub]
#[derive(Clone, Copy)]
struct Planned {
    entry_id: u64,
    node_id: NodeID,
    /// Whether the node is a link, whose pin the entry moves ([`plan_pins`]) rather than rewriting
    /// its content.
    link: bool,
    content: Content,
}

/// The apply plan of a batch: its file entries, validated, and the pin moves of its link entries,
/// which only a batch naming a link node has.
#[lore_macro::test_pub]
struct Plan {
    files: Vec<Planned>,
    pins: Option<Box<PinPlan>>,
}

/// Check every entry against the tree and against the rest of the batch,
/// producing the apply plan. Mutates nothing; the first invalid entry rejects
/// the batch. The link entries are then checked as [`plan_pins`] says.
///
/// A discarded slot and a slot the allocator never handed out both read back as
/// ordinary directories, so each is refused on its own terms rather than left to
/// the kind check, which would report the wrong reason. Since every allocated
/// node has a name, a zero name length is what separates the second from a real
/// node.
///
/// An entry is read through its view ([`NodeModifies::view`]) where the checks need it rather than
/// held across the read of its node, which would make every modify's future larger by the view's
/// size.
///
/// Checks `cancellation` before each entry, and at a cancel reports every entry cancelled and fails
/// with `Cancelled`. A read of the tree takes no cancel, and a node it cannot read is refused as
/// unknown.
#[lore_macro::test_pub]
async fn plan_entries<A: NodeModifies>(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    args: &A,
    cancellation: &CancellationCheck,
) -> Result<Plan, ModifyError> {
    let entries = args.entries();
    let mut planned: Vec<Planned> = Vec::with_capacity(entries.len());
    let mut targets: HashSet<NodeID> = HashSet::with_capacity(entries.len());
    let mut ids: HashSet<u64> = HashSet::with_capacity(entries.len());
    let mut links = false;

    for (index, item) in entries.iter().enumerate() {
        if cancellation.check().is_err() {
            return Err(cancel_modifies(args));
        }
        let entry_id = A::view(item).entry_id;
        if entry_id != 0 && !ids.insert(entry_id) {
            return Err(reject(entry_id, index, "two entries share one caller id"));
        }
        if !targets.insert(A::view(item).node_id) {
            return Err(reject(
                entry_id,
                index,
                "two entries modify one node; send the intended final value once",
            ));
        }

        if A::view(item).mode & NodeFileMode::RESERVED != 0 {
            return Err(reject(entry_id, index, "mode sets a bit reserved for Lore"));
        }

        let Ok(node) = state.node(context.clone(), A::view(item).node_id).await else {
            return Err(reject(entry_id, index, "node id is unknown"));
        };
        let ModifyView {
            node_id,
            mode,
            size,
            address,
            stored,
            ..
        } = A::view(item);
        if node.is_discarded() {
            return Err(reject(entry_id, index, "node has been deleted"));
        }
        if node.is_staged_delete() {
            return Err(reject(entry_id, index, "node is staged for deletion"));
        }
        if node_id != ROOT_NODE && node.name_length == 0 {
            return Err(reject(
                entry_id,
                index,
                "node id does not resolve to a named node",
            ));
        }
        let link = node.is_link();
        links |= link;
        if !link && stored.is_some() {
            return Err(reject(
                entry_id,
                index,
                "the node is not a link: only a link has a branch and link flags",
            ));
        }
        if !link && !node.is_file() {
            return Err(reject(
                entry_id,
                index,
                "only a file or a link carries content to modify: a directory's is derived at commit",
            ));
        }

        // A symbolic link node keeps its flag: the caller's mode bits cover only bits 0 to 12,
        // and the entry's size and address repoint the link, which is checked at the node's
        // path the same way an add checks it.
        let mut mode = mode;
        if node.mode & NodeFileMode::SYMBOLIC_LINK != 0 {
            let node_path: RelativePath = state
                .node_path(context.clone(), node_id)
                .await
                .unwrap_or_default()
                .parse()
                .unwrap_or_default();
            if is_root_ignore_file_path(&node_path) {
                return Err(reject(
                    entry_id,
                    index,
                    "a symbolic link cannot sit at the root ignore file's path",
                ));
            }
            let text = lore_revision::immutable::read(
                context.clone(),
                address,
                Some(0..MAX_SYMLINK_TEXT_BYTES + 1),
                lore_revision::immutable::read_options_from_repository(context),
            )
            .await;
            let valid = match text {
                Ok(text) if text.len() <= MAX_SYMLINK_TEXT_BYTES && text.len() as u64 == size => {
                    match std::str::from_utf8(&text) {
                        Ok(text) => validate_link_text(text, link_depth(&node_path)).is_ok(),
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
            mode |= NodeFileMode::SYMBOLIC_LINK;
        }

        planned.push(Planned {
            entry_id,
            node_id,
            link,
            content: Content {
                mode,
                size,
                address,
            },
        });
    }

    let pins = if links {
        let pins = Box::pin(plan_pins(state, context, args, &planned, cancellation)).await?;
        planned.retain(|item| !item.link);
        Some(pins)
    } else {
        None
    };
    Ok(Plan {
        files: planned,
        pins,
    })
}

/// How a refusal of the link checks names the mount an entry reaches: by the entry, which names a
/// node rather than a path.
const MOUNT_OF_ENTRY: &str = "the node the entry names";

/// The pin moves of the link entries of a batch, as the checks settled them.
#[lore_macro::test_pub]
struct PinPlan {
    /// Each linked repository the link entries reach, with the move of its pin.
    moves: Vec<PinMove>,
    /// Each link entry, in batch order.
    entries: Vec<PinEntry>,
}

/// A link entry of a batch: its caller id, the link node it names, and the index in
/// [`PinPlan::moves`] of the move of its repository's pin.
#[derive(Clone, Copy)]
struct PinEntry {
    entry_id: u64,
    node_id: NodeID,
    pin: usize,
}

/// The move of the pin of a linked repository, which every mount of it takes: the revision, and the
/// stored branch and link flags where the entries set them.
struct PinMove {
    repository: RepositoryId,
    revision: Hash,
    stored: Option<(BranchId, u32)>,
    /// The tree's mounts of the repository, in the order of the link list.
    mounts: Vec<MountMove>,
}

/// The move of a mount of a linked repository: the mount as the checks read it, and the pin its
/// link node takes, `None` where it pins the revision already.
struct MountMove {
    settled: SettledMount,
    target: Option<LinkPin>,
}

impl PinMove {
    /// The row `row`, a mount of the repository, takes: the revision, and the stored branch and
    /// link flags set, or its own. `None` where `row` holds them already.
    fn row(&self, row: &LinkReference) -> Option<LinkReference> {
        let (branch, flags) = self.stored.unwrap_or((row.branch(), row.flags()));
        let moved = LinkReference::new(
            self.repository,
            branch,
            self.revision,
            row.local_node(),
            flags,
        );
        (!moved.stores_same(row)).then_some(moved)
    }
}

/// Check the link entries of the batch, those of `planned` naming a link node, against the tree's
/// link list and against each other, and settle the move of each linked repository's pin. Mutates
/// nothing; the first invalid entry rejects the batch.
///
/// The link list is read once, and each linked repository's move is settled once, by the first
/// entry reaching it ([`read_pin_move`]), so a rejection names the first link entry of the batch
/// that breaks a rule. Every entry reaching a repository must give its revision, and the stored
/// branch and link flags where it gives them. Rejected are also a zero revision, link flags
/// holding a bit that is not a link flag, an address naming another repository than the link's,
/// and a link node that has no row in the link list. A row whose node is not a live link of its
/// repository ([`is_stale_row`]) is no mount.
///
/// Boxed by [`plan_entries`], so only a batch naming a link node builds its future. Checks
/// `cancellation` before each link entry, before the revision a repository moves to is read and
/// before each mount of it, and at a cancel, or a read that answers `Cancelled`, reports every
/// entry cancelled and fails with `Cancelled`.
#[lore_macro::test_pub]
async fn plan_pins<A: NodeModifies>(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    args: &A,
    planned: &[Planned],
    cancellation: &CancellationCheck,
) -> Result<Box<PinPlan>, ModifyError> {
    let entries = args.entries();
    let links = planned
        .iter()
        .enumerate()
        .filter(|(_, item)| item.link)
        .map(|(index, item)| (index, item.node_id));
    let rows = match state.link_list(context.clone()).await {
        Ok(rows) => rows,
        Err(error) if error.is_cancelled() => return Err(cancel_modifies(args)),
        Err(error) => {
            let (first, _) = links.clone().next().unwrap_or_default();
            let entry_id = planned[first].entry_id;
            return Err(reject_internal(
                |code| emit_modify_error(entry_id, code),
                first,
                error,
                "read the link list",
            ));
        }
    };
    let count = links.clone().count();
    let mut settled = SettledPins {
        rows: &rows,
        moves: Vec::with_capacity(count),
        index: HashMap::with_capacity(count),
    };
    let mut pin_entries = Vec::with_capacity(count);
    for (index, node_id) in links {
        if cancellation.check().is_err() {
            return Err(cancel_modifies(args));
        }
        let view = A::view(&entries[index]);
        let node = match state.node(context.clone(), node_id).await {
            Ok(node) => node,
            Err(error) if error.is_cancelled() => return Err(cancel_modifies(args)),
            Err(error) => {
                let report = |code| emit_modify_error(view.entry_id, code);
                return Err(reject_internal(report, index, error, "read the link node"));
            }
        };
        let repository = RepositoryId::from(node.address.context);
        refuse_pin_fields(&view, index, repository)?;
        let pin = match pin_of(
            state,
            context,
            &mut settled,
            repository,
            &view,
            index,
            cancellation,
        )
        .await
        {
            Ok(pin) => pin,
            Err(error) if error.is_cancelled() => return Err(cancel_modifies(args)),
            Err(error) => return Err(error),
        };
        let pin_move = &settled.moves[pin];
        if !pin_move
            .mounts
            .iter()
            .any(|mount| mount.settled.row.local_node() == node_id)
        {
            return Err(reject_unregistered(&view, index));
        }
        refuse_other_move(&view, index, pin_move)?;
        pin_entries.push(PinEntry {
            entry_id: view.entry_id,
            node_id,
            pin,
        });
    }
    Ok(Box::new(PinPlan {
        moves: settled.moves,
        entries: pin_entries,
    }))
}

/// The pin moves the checks of a batch settle, each linked repository's once, against `rows`, the
/// tree's link list.
struct SettledPins<'a> {
    rows: &'a [LinkReference],
    moves: Vec<PinMove>,
    /// The index in `moves` of each repository's move.
    index: HashMap<RepositoryId, usize>,
}

/// The index in `settled` of the move of `repository`'s pin, which `view`, entry `index`, reaches:
/// the one an earlier entry settled, or else the move [`read_pin_move`] reads, which it adds.
/// Before it reads, it refuses a link `view` names that has no row in the link list, so that such
/// a link reads no revision. Answers `Cancelled` where the reads do, reporting no entry.
async fn pin_of(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    settled: &mut SettledPins<'_>,
    repository: RepositoryId,
    view: &ModifyView,
    index: usize,
    cancellation: &CancellationCheck,
) -> Result<usize, ModifyError> {
    if let Some(&pin) = settled.index.get(&repository) {
        return Ok(pin);
    }
    if !settled
        .rows
        .iter()
        .any(|row| row.registers(repository, view.node_id))
    {
        return Err(reject_unregistered(view, index));
    }
    let pin = read_pin_move(
        state,
        context,
        settled.rows,
        repository,
        view,
        index,
        cancellation,
    )
    .await?;
    settled.moves.push(pin);
    settled.index.insert(repository, settled.moves.len() - 1);
    Ok(settled.moves.len() - 1)
}

/// Refuses link entry `view`, entry `index`, naming a link of `repository`, where its link flags
/// hold a bit that is not a link flag, where it moves the link to the zero revision, and where its
/// address names another repository.
fn refuse_pin_fields(
    view: &ModifyView,
    index: usize,
    repository: RepositoryId,
) -> Result<(), ModifyError> {
    if let Some((_, flags)) = view.stored
        && LinkFlags::from_bits(flags).is_none()
    {
        return Err(reject(
            view.entry_id,
            index,
            "flags hold a bit that is not a link flag",
        ));
    }
    if view.address.hash.is_zero() {
        return Err(reject(
            view.entry_id,
            index,
            "the entry moves the link to no revision",
        ));
    }
    if !view.address.context.is_zero() && RepositoryId::from(view.address.context) != repository {
        return Err(reject(
            view.entry_id,
            index,
            "the address names another repository than the link's",
        ));
    }
    Ok(())
}

/// Rejects link entry `view`, entry `index`, whose link node has no row in the link list.
fn reject_unregistered(view: &ModifyView, index: usize) -> ModifyError {
    reject(
        view.entry_id,
        index,
        "the link has no row in the link list, so its pin cannot move",
    )
}

/// Refuses link entry `view`, entry `index`, where it moves `pin`, the move of its repository's pin
/// another entry settled, to another revision, or onto another branch or with other link flags.
fn refuse_other_move(view: &ModifyView, index: usize, pin: &PinMove) -> Result<(), ModifyError> {
    let reason = if view.address.hash != pin.revision {
        "another entry moves the linked repository to another revision"
    } else if view.stored != pin.stored {
        "another entry moves the linked repository onto another branch or with other flags"
    } else {
        return Ok(());
    };
    Err(reject(view.entry_id, index, reason))
}

/// The move of the pin of `repository`, which `view`, entry `index`, is the first of the batch to
/// reach, to the revision it gives, with the stored branch and link flags it gives, over every
/// mount of the repository among `rows`, the tree's link list. Reads the revision, and refuses a
/// link into the tree's own repository, a revision that cannot be read and a link that would close
/// a cycle ([`refuse_link_cycle`]). Then reads each mount's link node, and the revision it pins,
/// and finds the folder it exposes again by path in the new revision ([`read_mount_repin`]),
/// refusing a path that is not a folder there, and, as a read that fails, a mount whose pin moves
/// and whose link node exposes no folder of the revision it pins. Checks `cancellation` before the
/// revision is read and before each mount, and answers `Cancelled` at a cancel, or where a read
/// answers it, reporting no entry.
async fn read_pin_move(
    state: &Arc<State>,
    context: &Arc<RepositoryContext>,
    rows: &[LinkReference],
    repository: RepositoryId,
    view: &ModifyView,
    index: usize,
    cancellation: &CancellationCheck,
) -> Result<PinMove, ModifyError> {
    let entry_id = view.entry_id;
    let report = |code| emit_modify_error(entry_id, code);
    let revision = view.address.hash;
    let link = context.to_link_context(repository).await;
    let holders = [context.id];
    if let Err(error) = refuse_link_into_holder(&link, &holders, MOUNT_OF_ENTRY).await {
        return Err(reject_link(report, index, error));
    }
    cancellation.check()?;
    let linked = match State::deserialize(link.clone(), revision).await {
        Ok(linked) => linked,
        Err(error) => {
            return Err(reject_unreadable(
                report,
                index,
                error,
                "read the revision the entry moves the link to",
            ));
        }
    };
    if let Err(error) = refuse_link_cycle(&link, &linked, &holders, MOUNT_OF_ENTRY).await {
        return Err(reject_link(report, index, error));
    }
    let mut states = vec![linked];
    let mut mounts = Vec::new();
    for row in rows.iter().filter(|row| row.repository() == repository) {
        cancellation.check()?;
        let node = match state.node(context.clone(), row.local_node()).await {
            Ok(node) => node,
            Err(error) => return Err(reject_internal(report, index, error, "read a link node")),
        };
        if is_stale_row(row, &node) {
            continue;
        }
        match read_mount_repin(&link, row.local_node(), &node, revision, &mut states).await {
            Ok(moved) => mounts.push(MountMove {
                settled: SettledMount::new(row, &node),
                target: moved.map(|mount| mount.target()),
            }),
            Err(error) if error.is_invalid_path() => {
                report(LoreErrorCode::InvalidArguments);
                let reason = format!(
                    "entry {index}: the path of the folder a mount exposes is not a folder in the \
                     revision the entry moves the link to"
                );
                let refused = InvalidArguments { reason }.chain_err_from(error, "carry a mount");
                return Err(ModifyError::InvalidArguments(refused));
            }
            Err(error) => {
                return Err(reject_unreadable(
                    report,
                    index,
                    error,
                    "read the revisions a mount of the linked repository moves between",
                ));
            }
        }
    }
    Ok(PinMove {
        repository,
        revision,
        stored: view.stored,
        mounts,
    })
}

/// Rewrite every planned file node, then move the pins of the plan's link entries
/// ([`apply_pins`]).
///
/// File entries are independent — each rewrites fields on a slot that already exists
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
    internal: &Arc<RevisionTreeInternal>,
    claim: SharedClaim,
    context: Arc<RepositoryContext>,
    cancellation: &CancellationCheck,
    plan: Plan,
) -> Result<(), ModifyError> {
    let Plan { files, pins } = plan;
    let total = files.len() + pins.as_ref().map_or(0, |pins| pins.entries.len());
    let (mut applied, mut strongest) = rewrite_files(files, &claim, &context, cancellation).await;
    if let Some(pins) = pins {
        let (count, failure) = apply_pins(*pins, internal, &claim, cancellation).await;
        applied += count;
        strongest.merge(failure);
    }
    let staged = {
        let _no_cancel = no_cancel();
        stage_queued_promoted_moves(&context, claim.state()).await
    };
    strongest.batch_outcome(applied, total, staged, "node modifies")
}

/// Rewrite `files` over at most one task per processor, each taking a contiguous range of them, as
/// [`apply_plan`] describes, and answer how many landed and the strongest failure among the others,
/// a task that died counting as `Internal`.
async fn rewrite_files(
    files: Vec<Planned>,
    claim: &SharedClaim,
    context: &Arc<RepositoryContext>,
    cancellation: &CancellationCheck,
) -> (usize, EntryFailure) {
    let files_total = files.len();
    let task_count = processor_count().min(files_total).max(1);
    let chunk = files_total.div_ceil(task_count).max(1);
    let planned = Arc::new(files);

    let mut tasks: JoinSet<(usize, EntryFailure)> = JoinSet::new();
    for start in (0..files_total).step_by(chunk) {
        let end = (start + chunk).min(files_total);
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
    (applied, strongest)
}

/// Move the pins of `plan`, in a task of its own the call waits for ([`move_pins`]), so a call
/// dropped part way still registers the rows of the mounts it moved. The task holds a share of the
/// call's claim and a guard of its own on the handle, so a commit and a close wait for it.
///
/// Every link entry reports its outcome once the task has ended, that of its repository's move,
/// and the count of those that landed and the strongest failure are answered. Checks
/// `cancellation` before it starts the task, and at a cancel reports every entry cancelled. A
/// handle closed meanwhile, and a task that ends without a result, fail every entry as `Internal`.
async fn apply_pins(
    plan: PinPlan,
    internal: &Arc<RevisionTreeInternal>,
    claim: &SharedClaim,
    cancellation: &CancellationCheck,
) -> (usize, EntryFailure) {
    let PinPlan { moves, entries } = plan;
    let every = |failure: EntryFailure| {
        for entry in &entries {
            emit_modify_error(entry.entry_id, failure.code());
        }
        (0, failure)
    };
    if cancellation.check().is_err() {
        return every(EntryFailure::CANCELLED);
    }
    let Some(guard) = RevisionTreeGuard::join(internal.clone()) else {
        return every(EntryFailure::INTERNAL);
    };
    let work = PinWork {
        moves,
        context: internal.repository_context.clone(),
        cancellation: cancellation.clone(),
    };
    let Ok(outcomes) = lore_spawn!(subtask!(move_pins(claim.clone(), guard, work))).await else {
        return every(EntryFailure::INTERNAL);
    };
    let mut applied = 0;
    let mut strongest = EntryFailure::NONE;
    for entry in &entries {
        let failure = outcomes[entry.pin];
        if failure.failed() {
            emit_modify_error(entry.entry_id, failure.code());
            strongest.merge(failure);
        } else {
            emit_modify_complete(entry.entry_id, entry.node_id, LoreErrorCode::None);
            applied += 1;
        }
    }
    (applied, strongest)
}

/// What the task moving the pins of a batch works on ([`move_pins`]): the moves, and the call's
/// context and cancellation.
struct PinWork {
    moves: Vec<PinMove>,
    context: Arc<RepositoryContext>,
    cancellation: CancellationCheck,
}

/// Move the pins of `work`, one repository after another under the State's moves permit, and
/// register the rows of the mounts moved in one edit before the permit is given back, answering
/// the outcome of each move. A C API delete takes the rows of the links it removes out of the link
/// list under the same permit, so it finds each link with its row or neither.
///
/// The link list is read again once the permit is taken, and a repository whose mounts there are
/// not those the checks settled fails its move before any mount of it moves ([`move_mounts`]). A
/// link list that cannot be read fails every move. The rows go into that list
/// ([`State::link_register_into`]). A repository's mounts move one after another, and one that
/// fails fails the move, the mounts moved before it keeping their new pin and row and the others
/// their old. The permit's wait ends at a cancel, which fails every move as cancelled;
/// `cancellation` is checked before each repository, and once cancelled no further repository
/// moves and the rest are cancelled, the rows of those moved still registered.
/// `claim`, the call's share of the handle's tree, and `guard`, which keeps a close waiting, are
/// held to the end.
async fn move_pins(
    claim: SharedClaim,
    guard: RevisionTreeGuard,
    work: PinWork,
) -> Vec<EntryFailure> {
    let PinWork {
        moves,
        context,
        cancellation,
    } = work;
    let state: &State = claim.state();
    let permit = match unless_cancelled(state.moves_permit()).await {
        Ok(Ok(permit)) => permit,
        Ok(Err(error)) => return vec![EntryFailure::of(&error); moves.len()],
        Err(_) => return vec![EntryFailure::CANCELLED; moves.len()],
    };
    let listed = match state.link_list(context.clone()).await {
        Ok(listed) => listed,
        Err(error) => return vec![EntryFailure::of(&error); moves.len()],
    };
    let mut outcomes = vec![EntryFailure::NONE; moves.len()];
    let mut rows = Vec::with_capacity(moves.iter().map(|pin| pin.mounts.len()).sum());
    let mut stopped = false;
    for (pin, outcome) in moves.iter().zip(&mut outcomes) {
        stopped = stopped || cancellation.check().is_err();
        if stopped {
            *outcome = EntryFailure::CANCELLED;
            continue;
        }
        if let Err(error) = move_mounts(state, &context, pin, &listed, &mut rows).await {
            *outcome = EntryFailure::of(&error);
        }
    }
    if !rows.is_empty()
        && let Err(error) = state.link_register_into(listed, &rows)
    {
        let failure = EntryFailure::of(&error);
        for outcome in &mut outcomes {
            if !outcome.failed() {
                *outcome = failure;
            }
        }
    }
    drop(permit);
    drop(guard);
    outcomes
}

/// Move every mount of `pin`, for a caller holding the moves permit, pushing onto `rows` the row
/// each mount takes where it changes. The move fails with `SlowDown` before any mount moves where
/// the live links of the repository among `listed`, the link list read under the permit, are not
/// the mounts the checks settled ([`refuse_changed_mounts`]). A mount whose pin or row changes is
/// then marked staged and dirty as an edit, an added or moved link staying so
/// ([`State::staged_edit_flags`]), with the folders above it, so the commit records the change,
/// and a mount whose pin moves takes its new address and exposed folder: a mark that fails leaves
/// the node's pin as it was, and a target write that fails leaves it marked at its old pin. A write
/// that fails fails the move, the mounts before it moved and the others not.
async fn move_mounts(
    state: &State,
    context: &Arc<RepositoryContext>,
    pin: &PinMove,
    listed: &[LinkReference],
    rows: &mut Vec<LinkReference>,
) -> Result<(), StateError> {
    let settled = pin.mounts.iter().map(|mount| &mount.settled);
    refuse_changed_mounts(state, context, pin.repository, settled, listed).await?;
    for MountMove { settled, target } in &pin.mounts {
        let row = pin.row(&settled.row);
        if row.is_none() && target.is_none() {
            continue;
        }
        let link_node = settled.row.local_node();
        let (staged, dirty) =
            State::staged_edit_flags(&state.node(context.clone(), link_node).await?);
        state
            .node_mark(context, link_node, Mark::staged_and_dirty(staged, dirty))
            .await?;
        if let Some(target) = *target {
            state
                .node_set_link_target(context, link_node, target)
                .await?;
        }
        rows.extend(row);
    }
    Ok(())
}

/// Rewrite a batch of file nodes' content fields, and move the pins of the links a batch names.
///
/// Each entry emits `RevisionTreeModifyComplete` carrying its own `entry_id` and
/// the node it names, before the call's `Complete`; on failure the reported node is
/// the invalid-node sentinel. For a file, `mode`, `size` and `address` take the values
/// the entry supplies. A directory is not modifiable: its size and address are
/// derived at commit. A zero `address.context` preserves the file's existing
/// file id — unlike `add`, which generates one — because the node already
/// carries an identity and replacing it would record the edit as a move. A file
/// added or moved through this handle stays an addition or a move, which the
/// commit records with the new content. An empty batch succeeds.
///
/// An entry naming a link node moves the pin of its linked repository to the revision its
/// `address.hash` gives; a zero `address.context` keeps the linked repository, and the link keeps
/// its mode and stores no size. Every mount of that repository the tree holds moves, its link node
/// and its row in the link list together, each keeping its stored branch and link flags, and each
/// exposing the folder it exposed before, found again by path in the new revision. Each moved link
/// node is staged, so the commit records the move: as an edit, or still as an addition or a move
/// where it is staged so. Entries reaching one linked repository must move it to one revision, and
/// it moves once. The checks are [`plan_pins`]'s: they read the revision each repository moves
/// to and each revision its mounts pin, and reject a link node with no row in the link list, a
/// zero revision, an address naming another repository than the link's, a revision the store does
/// not hold, a link into the tree's own repository or one that would close a cycle, and a mount
/// whose folder's path is not a folder in the new revision. A row whose node is not a live link of
/// its repository is no mount: it keeps its pin, and the commit then fails where that pin differs
/// from the mounts', as it does where the tree's mounts of one repository disagree on branch or
/// link flags, each keeping its own. The pins move after the file entries, under the tree's moves
/// permit, in a task the call waits for, so a call dropped part way still registers the row of each
/// mount it moved ([`apply_pins`]).
///
/// The call as a whole reports on `RevisionTreeBatchComplete`, carrying the
/// call's own `batch_id` and firing exactly once — after any per-entry
/// terminals and before `Complete`. A failure that belongs to the call rather
/// than to one entry is reported only there: an unknown or closed handle, and an
/// apply task of file entries that died without reporting the entries it still held. A link entry
/// whose pin cannot move, as the handle closed after the checks or the task moving the pins ended
/// without a result, reports `Internal` on its own event.
///
/// Every entry is checked before any node is rewritten, and a single bad entry
/// rejects the whole call with `INVALID_ARGUMENTS` on that entry's `entry_id`,
/// leaving every target untouched. The reason names the entry's batch index, since
/// `entry_id` may be `0` on several entries at once. Rejected are a node id
/// that is unknown, that addresses a slot holding no node, that has been deleted, or
/// that names a directory; a node id another entry in the same batch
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
/// leave part of the batch rewritten, and part of a repository's mounts moved:
/// nothing is rolled back, the handle stays usable, and no revision is published until
/// `commit`.
///
/// File entries are independent, since a rewrite touches no parent or sibling chain,
/// so they are split into contiguous ranges over at most one task per
/// processor and run with no barrier between them: per-entry events are not
/// ordered by entry index.
///
/// Concurrent calls are not serialized against each other. Two calls rewriting
/// one node race and it keeps whichever wrote last; batch edits that may collide
/// into one call, which rejects the duplicate. Where the mounts of a linked repository, or the
/// revision, branch, link flags or exposed folder of one, are no longer those the checks read once
/// the call holds the moves permit, as after another call adds, deletes or restores a mount or
/// moves its pin, the move of that repository's pin fails with `SlowDown` before any mount of it
/// moves ([`move_mounts`]).
///
/// Concurrency covers entries in different node blocks: each rewrite takes its
/// target's block write lock for the field write, so entries sharing a block —
/// which sequentially allocated node ids usually do — serialize on it.
///
/// A cancel stops the call while it waits for a commit on the handle, before it checks the next
/// entry, the next link node it reads, the next revision a link moves to and the next mount it
/// reads, before the next file entry an apply task would start, before it starts to move pins,
/// while it waits for the moves permit, and before the next linked repository whose pin it would
/// move. Stopped while it waits for the commit or checks the
/// entries, it reports every entry cancelled and leaves the tree untouched. Stopped after the
/// checks, it waits for the entries it started, which run to their end and report their own
/// outcome, registers the rows of the mounts it moved, reports each other entry cancelled, and
/// stages the moves queued on the tree, which takes no cancel. It fails with `Cancelled`, with
/// `Internal` where that staging failed and no entry failed otherwise, or with the call's error
/// for an entry that failed otherwise, `SlowDown` or `Internal`.
pub fn modify(
    globals: LoreGlobalArgs,
    args: LoreRevisionTreeModifyArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, modify_impl)
}

/// Plan and apply one batch of `lore_revision_tree_modify` or `lore_revision_tree_link_update`.
/// Split out of the dispatcher closure so the batch terminal fires on every path the batch can
/// take, including an early return.
pub(crate) async fn modify_batch<A: NodeModifies>(
    internal: Arc<RevisionTreeInternal>,
    args: A,
) -> Result<(), ModifyError> {
    if args.entries().is_empty() {
        return Ok(());
    }
    let context = internal.repository_context.clone();
    let Ok(claim) = unless_cancelled(internal.claim_shared()).await else {
        return Err(cancel_modifies(&args));
    };
    let cancellation = CancellationCheck::current();
    let plan = plan_entries(claim.state(), &context, &args, &cancellation).await?;
    apply_plan(&internal, claim, context, &cancellation, plan).await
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
