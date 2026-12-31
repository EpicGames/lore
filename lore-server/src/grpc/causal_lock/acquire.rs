// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The `Acquire` stream: one lock transaction, from `Open` to `Confirmed`.
//!
//! `Open` pins the holder branch's latest revision and resolves its scope. Each `Entry` resolves
//! to the file's node at the pinned revision, is answered `NOT_UNMERGEABLE` where the file isn't
//! unmergeable there, and otherwise joins the transaction's reservations, which run
//! through [`reserve_all`] in rounds: a round takes every entry the stream has received so far, up
//! to [`ROUND`], reserves them through the window of the store's in-flight writes, and decides each
//! reserved entry once the round settles. An entry whose file content isn't its chain latest's is
//! held back and walked with others in node-block order ([`CaughtUpWalk`]), in groups of at most
//! [`WALK_GROUP`] and, for the paths of entries the branch lacks, about [`WALK_PATH_BYTES`], once a
//! round ends with that many held, at `EndOfEntries`, or at `Confirm`. A
//! denied entry's reservation is cancelled at the end of its round or of its walk.
//!
//! Where `Open` names a branch to move locks from, an entry whose key that branch holds for the
//! caller reserves nothing: it is decided against the chain the refused reservation found, and at
//! `Confirm` its lock moves with one conditional write ([`Moves`]). Until then the source branch
//! holds the lock, so a stream that ends without confirming has nothing of it to undo. Where
//! `Open.moves_only` is set, the stream takes no new lock: an entry whose lock that branch doesn't
//! hold for the caller is granted as moved, its reservation, where it took one, is cancelled at the
//! end of its round, and the confirm names it as not moved ([`Acquisition::decide_gone`]).
//!
//! Per entry the stream keeps its [`Reservation`], one bit of what it decided, and what the
//! transaction keeps; an entry's outcome is dropped once its result is sent. An entry whose chain
//! has a latest entry also keeps the chain's revision until `Confirm`, 40 bytes. All of it comes to
//! about 180 bytes an entry, and up to twice that while the stream's lists grow; and at `Confirm`,
//! where the branch moved, added or deleted files the transaction reserves or moves the locks of,
//! up to about 110 bytes for each such file. An entry whose lock moves keeps up to about 150 bytes
//! more ([`Moving`]), the space of the map that holds it included.
//!
//! The stream reads the repository's enforcement keys once, at `Open`, and holds both axes
//! advisory whatever they say: it grants what strict chain enforcement would deny for
//! `CHAIN_BEHIND` or `INDETERMINATE`, with the denial in `strict_outcome`, and counts it in
//! `advisory.allowed`. Only the chain axis bears on an acquisition.
//!
//! A call inside the server drives an [`Acquisition`] of its own for entries it has resolved, with no
//! client stream ([`call`]). It keeps the result of each entry it isn't newly granted, about 240
//! bytes, until it ends.

use std::collections::HashMap;
use std::collections::hash_map;
use std::pin::Pin;
use std::sync::Arc;

use bytes::Bytes;
use futures::FutureExt;
use futures::StreamExt;
use futures::TryStreamExt;
use lore_base::lore_spawn_guarded;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::LockResource;
use lore_proto::lore::error::v1::ErrorReason;
use lore_proto::lore::lock::v1 as lock_v1;
use lore_proto::lore::lock::v1::Outcome;
use lore_proto::lore::lock::v1::acquire_request::Msg as Request;
use lore_proto::lore::lock::v1::acquire_response::Msg as Response;
use lore_revision::branch;
use lore_revision::change::NodeChangeState;
use lore_revision::filter::FilterMode;
use lore_revision::lock::LockError;
use lore_revision::lock::LockQuery;
use lore_revision::lock::LockStore;
use lore_revision::lock::causal::Chain;
use lore_revision::lock::causal::IN_FLIGHT;
use lore_revision::lock::causal::Latest;
use lore_revision::lock::causal::LockHolder;
use lore_revision::lock::causal::Move;
use lore_revision::lock::causal::ReleasedLock;
use lore_revision::lock::causal::Reservation;
use lore_revision::lock::causal::ReservationConflict;
use lore_revision::lock::causal::ReservationFailure;
use lore_revision::lock::causal::TransactionId;
use lore_revision::lock::causal::entry_key;
use lore_revision::lock::causal::transaction::Reserve;
use lore_revision::lock::causal::transaction::Reserved;
use lore_revision::lock::causal::transaction::Transaction;
use lore_revision::lock::causal::transaction::reserve_all;
use lore_revision::lock::util::assemble_resource_for_path;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::node::Node;
use lore_revision::node::NodeBlock;
use lore_revision::node::NodeID;
use lore_revision::node::NodeIDExt;
use lore_revision::repository::RepositoryContext;
use lore_revision::revision::caught_up::CaughtUpWalk;
use lore_revision::revision::caught_up::Presence;
use lore_revision::revision::caught_up::Relation;
use lore_revision::revision::caught_up::WALK_GROUP;
use lore_revision::revision::caught_up::WalkEntry;
use lore_revision::revision::caught_up::Walked;
use lore_revision::revision::caught_up::relation_without_walk;
use lore_revision::revision::last_modified::is_gone;
use lore_revision::scope::ScopeId;
use lore_revision::state;
use lore_revision::state::State;
use lore_revision::state::StateError;
use lore_revision::state::no_link_traversal;
use lore_revision::unmergeable;
use lore_revision::unmergeable::UnmergeableExtensions;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio::time::Instant;
use tokio_stream::Stream;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Code;
use tonic::Status;
use tonic::codegen::http::Extensions;
use tracing::debug;
use tracing::warn;

use super::Shared;
use super::metrics::Surface;
use super::metrics::Tally;
use super::metrics::TransactionEnd;
use super::unlocked::UnlockNaming;
use super::unlocked::notify_unlocked;
use crate::grpc::extract_correlation_id;
use crate::grpc::get_repository;
use crate::grpc::get_user_id;
use crate::grpc::handlers::branch_push::PushAccess;
use crate::grpc::handlers::branch_push::check_push_access;
use crate::grpc::handlers::branch_push::ensure_name_maps_to_branch;
use crate::grpc::interpret_streaming_error;
use crate::grpc::is_elevated;
use crate::grpc::lock_service::LockHook;
use crate::grpc::lock_service::handle_lock_error;
use crate::grpc::log_server_error;
use crate::grpc::may_act_on_behalf;
use crate::grpc::refusal;
use crate::grpc::repository_metadata::lock_policy;
use crate::grpc::until_request_cancelled;
use crate::hooks::HookDispatcher;
use crate::util::core_hop::outliving_request;
use crate::util::setup_execution;

pub mod call;

/// The response stream of `Acquire`.
pub type AcquireStream =
    Pin<Box<dyn tokio_stream::Stream<Item = Result<lock_v1::AcquireResponse, Status>> + Send>>;

/// The holders of the original lock service's locks in an acquisition's scope on the paths of some
/// of its entries: each entry's index with one holder, its branch and owner.
type LegacyHolders = Vec<(usize, (BranchId, String))>;

/// The responses a stream queues for its client before it waits for the client to take them. An
/// `Acquire` stream keeps one of them for the status it ends with where it fails.
#[lore_macro::test_pub]
pub(super) const RESPONSES: usize = 64;

/// The most entries a round takes from the client before it reserves them: the client's
/// entries already received, up to this many, so that the reservations of a round overlap in
/// the store's window and a round's decisions stay bounded.
const ROUND: usize = 1_024;

/// The path of `entry` where the branch lacks its file, empty otherwise.
#[cfg(feature = "test-util")]
fn removed_path(entry: &WalkEntry) -> &str {
    match &entry.presence {
        Presence::Removed { path } => path,
        Presence::Held { .. } => "",
    }
}

/// The bytes of paths a walk group gathers before it is walked: a held-back entry the branch lacks
/// keeps no path, and the walk rebuilds each one's path as it gathers a group, which ends at
/// [`WALK_GROUP`] entries or once its paths reach this many bytes, its last path included. So a
/// stream holds the paths of one group at a time, at most this many bytes and one path more, and a
/// path longer than this is walked with no other path of its group. The walk of a file the branch
/// holds also reads that file's path, one at a time, where it looks up the holder's edit of a chain
/// marked kept or an add past a delta too large to read ([`CaughtUpWalk`]). While a line of the
/// group's deletion walk runs, it holds a copy of the paths of the deletions it follows
/// ([`carried`](lore_revision::revision::deletions::carried)), which the comparisons it spawns
/// keep, so the peak is about twice that. Lore caps no path's length, so the count alone doesn't
/// bound them. Costs nothing per entry beside the one path rebuild each removed entry takes, made
/// at its walk rather than at its decision.
#[lore_macro::test_pub]
pub(super) const WALK_PATH_BYTES: usize = 1 << 20;

/// The most locks one `resource_locked` or `resource_unlocked` notification names, beside
/// [`NOTIFIED_BYTES`] ([`NotificationPart`]).
#[lore_macro::test_pub]
pub(super) const NOTIFIED_LOCKS: usize = 1_024;

/// The most bytes of encoded resources one `resource_locked` or `resource_unlocked` notification
/// names, beside [`NOTIFIED_LOCKS`]: a quarter of the 4 MiB a subscriber decodes in one message,
/// leaving room for the rest of the event. Lore caps no path's length, so the count alone doesn't
/// bound a notification's size.
#[lore_macro::test_pub]
pub(super) const NOTIFIED_BYTES: usize = 1 << 20;

/// The most bytes `Open.owner` takes. An owner names a user, by a name or an id, which this leaves
/// room for. The lock store records it with each lock, and every `resource_locked` and
/// `resource_unlocked` notification carries it beside at most [`NOTIFIED_BYTES`] of resources, so
/// the bound keeps a notification far below the 4 MiB a subscriber decodes in one message.
#[lore_macro::test_pub]
pub(super) const MAX_OWNER_BYTES: usize = 256;

/// The resources of one `resource_locked` or `resource_unlocked` notification, built as each is
/// made: at most [`NOTIFIED_LOCKS`] resources and at most [`NOTIFIED_BYTES`] of them encoded
/// ([`encoded_resource_len`]). A caller readies each resource it makes ([`Self::ready`]), sends
/// the part and empties it where `ready` answers that it must, then adds the resource
/// ([`Self::push`]), so the part holds at most its budget of resources beside the one being made.
/// Only a resource that is cut is copied, its description at most [`NOTIFIED_BYTES`]. Its list
/// grows to at most [`NOTIFIED_LOCKS`] resources.
#[lore_macro::test_pub]
#[derive(Default)]
pub(super) struct NotificationPart {
    resources: Vec<LockResource>,
    bytes: usize,
}

impl NotificationPart {
    /// An empty part whose list holds `locks` resources, at most [`NOTIFIED_LOCKS`], without
    /// growing.
    #[lore_macro::test_pub]
    pub(super) fn with_capacity(locks: usize) -> Self {
        Self {
            resources: Vec::with_capacity(locks.min(NOTIFIED_LOCKS)),
            bytes: 0,
        }
    }

    /// Readies `resource` to join the part: cuts its description in place where its encoded
    /// length alone passes [`NOTIFIED_BYTES`] ([`cut_to_fit`]), and answers whether the part must
    /// be sent and emptied first, as it holds [`NOTIFIED_LOCKS`] resources or `resource` would take
    /// it past [`NOTIFIED_BYTES`]. Measures the resource from its fields' lengths.
    #[lore_macro::test_pub]
    pub(super) fn ready(&self, resource: &mut LockResource) -> bool {
        let len = cut_to_fit(resource);
        !self.resources.is_empty()
            && (self.resources.len() == NOTIFIED_LOCKS || self.bytes + len > NOTIFIED_BYTES)
    }

    /// Adds `resource`, which [`Self::ready`] readied.
    #[lore_macro::test_pub]
    pub(super) fn push(&mut self, resource: LockResource) {
        self.bytes += encoded_resource_len(&resource);
        self.resources.push(resource);
    }

    /// The part's resources.
    #[lore_macro::test_pub]
    pub(super) fn resources(&self) -> &[LockResource] {
        &self.resources
    }

    /// The bytes the part's resources take encoded.
    #[cfg(feature = "test-util")]
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// How many resources the part's list holds without growing.
    #[cfg(feature = "test-util")]
    pub fn capacity(&self) -> usize {
        self.resources.capacity()
    }

    /// Empties the part, keeping its list's allocation.
    #[lore_macro::test_pub]
    pub(super) fn clear(&mut self) {
        self.resources.clear();
        self.bytes = 0;
    }
}

/// Cuts the description of `resource`, where its encoded length passes [`NOTIFIED_BYTES`], at a
/// character boundary so that it encodes within that budget, the hash of its full path kept, and
/// answers its encoded length. The cut description is moved into an allocation of its own length,
/// one copy of at most [`NOTIFIED_BYTES`], so the full path's buffer is freed. Cutting the
/// description by the excess shortens the encoding by at least as much, since a shorter field never
/// takes a longer length prefix.
fn cut_to_fit(resource: &mut LockResource) -> usize {
    let len = encoded_resource_len(resource);
    if len <= NOTIFIED_BYTES {
        return len;
    }
    let description = &mut resource.description;
    let room = description.len().saturating_sub(len - NOTIFIED_BYTES);
    description.truncate(description.floor_char_boundary(room));
    description.shrink_to_fit();
    encoded_resource_len(resource)
}

/// The bytes `resource` takes in a notification's list of resources, its field key and length
/// included, as `lore.lock.Resource` encodes its branch, hash and path, each field counted though
/// an empty one is left out: from the fields' lengths, without building the message.
fn encoded_resource_len(resource: &LockResource) -> usize {
    let varint = |value: usize| (usize::BITS - (value | 1).leading_zeros()).div_ceil(7) as usize;
    let field = |len: usize| 1 + varint(len) + len;
    field(
        field(resource.branch.data().len())
            + field(resource.hash.data().len())
            + field(resource.description.len()),
    )
}

/// The most file ids one `NotTaken` message names. An id encodes to 18 bytes, so a message of this
/// many is about 18 KB, far below the 4 MiB a client decodes in one message.
const NOT_TAKEN_IDS: usize = 1_024;

/// Why a stream ended without confirming, and the status it fails with.
struct Failure {
    end: TransactionEnd,
    status: Status,
}

impl From<Status> for Failure {
    fn from(status: Status) -> Self {
        Self {
            end: TransactionEnd::Cancelled,
            status,
        }
    }
}

/// What the client's stream answered.
enum Next {
    /// A message.
    Message(Request),
    /// The client closed its side of the stream.
    Closed,
    /// No message has arrived yet.
    Nothing,
}

/// How a stream that didn't fail ended.
enum End {
    /// The transaction confirmed; the entries at these indices took their locks.
    Confirmed(Vec<usize>),
    /// The client confirmed a transaction that had given up, which took nothing.
    GaveUp,
    /// The client closed the stream without `Confirm`.
    Closed,
}

/// `FAILED_PRECONDITION` with an `ErrorInfo` of `reason`, naming the request field `field` where
/// the reason is about one.
fn precondition(reason: ErrorReason, field: Option<&str>, message: &str) -> Status {
    refusal(
        Code::FailedPrecondition,
        reason,
        field.map(|field| ("field", field.to_string())),
        message,
    )
}

/// `RESOURCE_EXHAUSTED` with an `ErrorInfo` of `ERROR_REASON_ENTRY_CAP` naming `cap`, the most
/// entries one stream takes: a refusal a client splits its acquisition at, and doesn't retry.
fn entry_cap_refusal(cap: u32) -> Status {
    refusal(
        Code::ResourceExhausted,
        ErrorReason::EntryCap,
        Some(("cap", cap.to_string())),
        &format!("An acquisition takes at most {cap} entries"),
    )
}

/// A failed read of the stream, by the kind of failure that decides its status.
pub(super) trait ReadFailure: std::fmt::Display + std::fmt::Debug {
    /// Whether the read stopped at the call's cancel.
    fn cancelled(&self) -> bool;
    /// Whether the store shed the read.
    fn shed(&self) -> bool;
    /// Whether the read failed on a bug rather than on a store it couldn't reach.
    fn bug(&self) -> bool;
}

impl ReadFailure for StateError {
    fn cancelled(&self) -> bool {
        self.is_cancelled()
    }

    fn shed(&self) -> bool {
        self.is_slow_down()
    }

    fn bug(&self) -> bool {
        self.is_internal()
    }
}

/// A branch read's every other failure is retryable, a bug included.
impl ReadFailure for branch::BranchError {
    fn cancelled(&self) -> bool {
        self.is_cancelled()
    }

    fn shed(&self) -> bool {
        self.is_slow_down()
    }

    fn bug(&self) -> bool {
        false
    }
}

/// The status a failed read fails the stream with: a cancel as `CANCELLED`, a shed read as
/// `RESOURCE_EXHAUSTED`, a bug as `INTERNAL`, and any other failure, such as a store that can't
/// be reached, as retryable `UNAVAILABLE`, each of the last two logged.
pub(super) fn read_status(error: &impl ReadFailure) -> Status {
    if error.cancelled() {
        Status::cancelled(error.to_string())
    } else if error.shed() {
        Status::resource_exhausted(error.to_string())
    } else if error.bug() {
        warn!(?error, "A causal lock request's read failed");
        Status::internal(error.to_string())
    } else {
        warn!(
            ?error,
            "A causal lock request's read failed, answered as unavailable"
        );
        Status::unavailable(error.to_string())
    }
}

/// `status`, answered as retryable `UNAVAILABLE` where it is `INTERNAL`: a read of the
/// repository's records at `Open` that failed, which a retry can clear.
pub(super) fn internal_as_unavailable(status: Status) -> Status {
    match status.code() {
        Code::Internal => Status::unavailable(status.message().to_string()),
        _ => status,
    }
}

/// The view of `repository` a lock request reads it through. Every read is strict, so that a store
/// that fails a read fails it rather than reads as missing what it holds, and a lookup of a path
/// enters no link by itself.
pub(super) fn strict_view(
    immutable: &Arc<dyn lore_storage::ImmutableStore>,
    mutable: &Arc<dyn lore_storage::MutableStore>,
    repository: RepositoryId,
) -> Arc<RepositoryContext> {
    Arc::new(
        RepositoryContext::new_server_context(
            immutable.clone(),
            mutable.clone(),
            repository,
            no_link_traversal(),
        )
        .strict_local_reads(),
    )
}

/// The metadata of `branch`, refused with `NOT_FOUND` where the repository has no such branch, and
/// with [`read_status`] where the read fails.
pub(super) async fn branch_metadata(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<lore_revision::metadata::Metadata, Status> {
    let hash = branch::metadata_hash(repository.clone(), branch)
        .await
        .map_err(|error| {
            if error.is_branch_not_found() {
                Status::not_found(format!("Branch {branch} not found"))
            } else {
                read_status(&error)
            }
        })?;
    branch::load_metadata(repository.clone(), hash)
        .await
        .map_err(|error| read_status(&error))
}

/// `INVALID_ARGUMENT` with an `ErrorInfo` of `reason` about the request field `field`.
pub(super) fn malformed(reason: ErrorReason, field: &str, message: String) -> Status {
    refusal(
        Code::InvalidArgument,
        reason,
        Some(("field", field.to_string())),
        &message,
    )
}

/// The 16-byte id `bytes` holds, refused with `INVALID_ARGUMENT` naming `field`: with
/// `ERROR_REASON_MISSING_REQUIRED_FIELD` where it is empty, and `ERROR_REASON_INVALID_FORMAT`
/// where it is of another length.
pub(super) fn context_field(bytes: &[u8], field: &str) -> Result<Context, Status> {
    match bytes.len() {
        0 => Err(malformed(
            ErrorReason::MissingRequiredField,
            field,
            format!("{field} is required"),
        )),
        len if len == size_of::<Context>() => Ok(Context::from(bytes)),
        _ => Err(malformed(
            ErrorReason::InvalidFormat,
            field,
            format!("{field} must be {} bytes", size_of::<Context>()),
        )),
    }
}

/// A bit per entry.
#[derive(Default)]
struct Bits(Vec<u64>);

impl Bits {
    fn get(&self, index: usize) -> bool {
        self.0
            .get(index / 64)
            .is_some_and(|word| word & (1 << (index % 64)) != 0)
    }

    fn set(&mut self, index: usize) {
        let word = index / 64;
        if word >= self.0.len() {
            self.0.resize(word + 1, 0);
        }
        self.0[word] |= 1 << (index % 64);
    }

    fn clear(&mut self, index: usize) {
        if let Some(word) = self.0.get_mut(index / 64) {
            *word &= !(1 << (index % 64));
        }
    }
}

/// The entries `queue` delivers, and the positions in `queue` of the deliveries a later delivery
/// of the same entry replaces. A bit per entry and a bit per delivery.
fn superseded(queue: &[Delivered]) -> (Bits, Bits) {
    let mut delivered = Bits::default();
    let mut superseded = Bits::default();
    for (position, item) in queue.iter().enumerate().rev() {
        let (Delivered::Reserved(index, _) | Delivered::Conflict(index, _)) = item else {
            continue;
        };
        if delivered.get(*index) {
            superseded.set(position);
        } else {
            delivered.set(*index);
        }
    }
    (delivered, superseded)
}

/// An outcome [`reserve_all`] delivered, kept until its round settles.
enum Delivered {
    /// The entry's key is reserved, and holds this chain.
    Reserved(usize, Chain),
    /// A lock holds the entry's key.
    Conflict(usize, Box<ReservationConflict>),
    /// The store failed to reserve an entry's key: the round's first such failure.
    Failed(Status),
}

impl Delivered {
    /// Whether the entry waits on another transaction's unconfirmed reservation.
    fn waits(&self) -> bool {
        matches!(self, Self::Conflict(_, conflict) if !conflict.holder.confirmed)
    }

    fn of(index: usize, outcome: Result<Chain, ReservationFailure>) -> Self {
        match outcome {
            Ok(chain) => Self::Reserved(index, chain),
            Err(ReservationFailure::Conflict(conflict)) => Self::Conflict(index, conflict),
            Err(ReservationFailure::Store(error)) => Self::Failed(handle_lock_error(&error)),
        }
    }
}

/// Where an entry's file stands at the pinned latest revision.
enum Resolved {
    /// The file is this node, holding this content.
    Held { node: NodeID, content: Hash },
    /// The branch lacks the file, which is this node of the client's revision.
    Removed { node: NodeID },
    /// Neither revision holds the file at the node.
    Missing,
    /// The file isn't unmergeable in the revision that holds it.
    Mergeable,
}

/// The client's revision, read once where an entry needs it, and `None` where the client named
/// no revision, the pinned one, or one the store doesn't hold.
type ClientState = tokio::sync::OnceCell<Option<Arc<State>>>;

/// The node `node` of `state` where it is the file `file`, and `None` where the state holds
/// another node there, none, or one the store no longer holds.
pub(super) async fn file_node(
    state: &State,
    repository: &Arc<RepositoryContext>,
    node: NodeID,
    file: Context,
) -> Result<Option<Node>, Status> {
    match file_block(state, repository, node, file).await {
        Ok(held) => Ok(held.map(|(_, found)| found)),
        Err(error) if is_gone(&error) => Ok(None),
        Err(error) => Err(read_status(&error)),
    }
}

/// The node at `path` in `state` where it is the file `file`, with its id, and `None` where the
/// state holds nothing there, another node, or one the store no longer holds.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn file_at_path<'a>(
    state: &'a State,
    repository: &'a Arc<RepositoryContext>,
    path: &'a str,
    file: Context,
) -> impl Future<Output = Result<Option<(NodeID, Node)>, Status>> + 'a {
    async move {
        let at = match state.locate_node(repository.clone(), path).await {
            Ok(found) => found.own_node(),
            Err(error) if is_gone(&error) || error.is_node_not_found() => None,
            Err(error) => return Err(read_status(&error)),
        };
        let Some(at) = at else {
            return Ok(None);
        };
        Ok(file_node(state, repository, at, file)
            .await?
            .map(|found| (at, found)))
    }
}

/// The block that holds node `node` of `state`, whose tree is read, with the node, where the node
/// is the file `file`, and `None` where it holds another node, or the tree has no such node. One
/// block read.
pub(super) async fn file_block(
    state: &State,
    repository: &Arc<RepositoryContext>,
    node: NodeID,
    file: Context,
) -> Result<Option<(Arc<NodeBlock>, Node)>, StateError> {
    if !node.is_valid_node_id() || NodeBlock::index(node) >= state.block_count() {
        return Ok(None);
    }
    let block = state
        .block(repository.clone(), NodeBlock::index(node))
        .await?;
    let found = *block.read().node(Node::index(node));
    Ok((found.is_file() && found.address.context == file).then_some((block, found)))
}

/// The state of `revision`, with its tree read so that its block count is known, or `None`
/// where the store no longer holds it; a failed read answers as [`read_status`] maps it.
pub(super) async fn read_state(
    repository: &Arc<RepositoryContext>,
    revision: Hash,
) -> Result<Option<Arc<State>>, Status> {
    state_with_tree(repository, revision)
        .await
        .map_err(|error| read_status(&error))
}

/// As [`read_state`], failing with the store's error, for which it logs nothing.
pub(super) async fn state_with_tree(
    repository: &Arc<RepositoryContext>,
    revision: Hash,
) -> Result<Option<Arc<State>>, StateError> {
    let state = match State::deserialize(repository.clone(), revision).await {
        Ok(state) => state,
        Err(error) if is_gone(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    match state.tree(repository.clone()).await {
        Ok(_) => Ok(Some(state)),
        Err(error) if is_gone(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether a file `changed` accepts has content that differs between `from` and `to`, or is in only
/// one of them. `repository` reads no linked repository, so the walk reports a link whose pin moved
/// as a change of the link node and reads nothing below it; a link node names no file. The walk of
/// the two trees reports a moved file as a delete at its old path and an add at its new one, so a
/// move that keeps the file's content changes nothing: the first half of an accepted file's change
/// is held, with its side and its content, keyed by its file id, until a half from the other side
/// arrives, which answers changed where the two contents differ; a second half from the same side
/// answers changed too. The walk stops at the first such answer, and otherwise runs to its end,
/// where an accepted file with one half left was added or deleted. A change whose two sides name
/// one file costs a comparison; each half of an accepted file costs a map lookup, and the map
/// allocates only once an accepted file has a half, holding at most one entry per accepted file
/// whose other half hasn't arrived.
async fn any_file_changed(
    repository: Arc<RepositoryContext>,
    from: Arc<State>,
    to: Arc<State>,
    changed: impl Fn(Context) -> bool,
) -> Result<bool, Status> {
    let mut halves = HashMap::new();
    let found = state::ChangeStream::spawn(async move |changes| {
        state::diff(
            repository.clone(),
            from,
            repository,
            to,
            None,
            None,
            &changes,
            FilterMode::empty(),
        )
        .await
    })
    .any(|change| {
        if change.from.address == change.to.address {
            return false;
        }
        let (from, to) = (file_id(&change.from), file_id(&change.to));
        if !from.is_zero() && from == to {
            return changed(from);
        }
        [(false, &change.from, from), (true, &change.to, to)]
            .into_iter()
            .any(|(added, side, file)| {
                let content = side.address.hash;
                !file.is_zero()
                    && changed(file)
                    && match halves.entry(file) {
                        hash_map::Entry::Occupied(other) => other.remove() != (!added, content),
                        hash_map::Entry::Vacant(first) => {
                            first.insert((added, content));
                            false
                        }
                    }
            })
    })
    .await
    .map_err(|error| read_status(&error))?;
    Ok(found || !halves.is_empty())
}

/// The file id of a side of a change, zero for a link node, whose context names the repository it
/// mounts rather than a file.
fn file_id(side: &NodeChangeState) -> Context {
    if side.is_link() {
        Context::default()
    } else {
        side.address.context
    }
}

/// A result for `file` with `outcome`, which names no scope: only a result that strict chain
/// enforcement denies as behind or indeterminate does.
fn entry_result(file: Context, outcome: Outcome) -> lock_v1::EntryResult {
    lock_v1::EntryResult {
        file_id: Bytes::copy_from_slice(file.data()),
        outcome: outcome as i32,
        ..Default::default()
    }
}

/// The off-protocol edit `latest` records, as a result names it.
fn off_protocol(latest: &Latest) -> Option<lock_v1::OffProtocol> {
    latest.off_protocol.map(|off| lock_v1::OffProtocol {
        revision: Bytes::copy_from_slice(off.revision.data()),
        branch: Bytes::copy_from_slice(off.branch.data()),
        at: off.at,
    })
}

/// A contention result for `file`, naming `holder`'s branch and user where known.
fn contention(file: Context, holder: Option<(BranchId, &str)>) -> lock_v1::EntryResult {
    let mut result = entry_result(file, Outcome::Contention);
    if let Some((branch, owner)) = holder {
        result.holder = Bytes::copy_from_slice(branch.data());
        result.holder_owner = owner.to_string();
    }
    result
}

/// What reads the paths of a stream's entries: the entries, and the revisions they were resolved
/// against.
struct Paths<'a> {
    entries: &'a [Reservation],
    pinned: &'a Arc<State>,
    client: &'a ClientState,
    repository: &'a Arc<RepositoryContext>,
    #[cfg(feature = "test-util")]
    probe: &'a super::test_util::AcquireProbe,
}

impl Paths<'_> {
    /// The path of entry `index`'s file, in the revision its node was resolved against.
    async fn path(&self, index: usize) -> Result<String, Status> {
        let entry = &self.entries[index];
        let state = if entry.resolved_revision == self.pinned.revision() {
            self.pinned
        } else {
            match self.client.get() {
                Some(Some(state)) => state,
                Some(None) | None => {
                    return Err(Status::internal(
                        "An entry names a revision the stream didn't read",
                    ));
                }
            }
        };
        state
            .node_path(self.repository.clone(), entry.node_id)
            .await
            .map_err(|error| read_status(&error))
    }

    /// Appends to `holders`, for each entry at `indices` whose path `store`, the original lock
    /// service's lock store, holds a lock on for a branch of `repository` in `scope`, the entry's
    /// index with the branch and owner of the first such lock, in the order the queries complete.
    /// Reads whether a branch is in `scope` once per branch a stream meets, keeping it in
    /// `scopes`, sorted by branch, a binary search per lock checked, and appends nothing where the
    /// server has no such store. Asks the store once whether
    /// `repository` holds any lock, and where it holds none, reads no path; otherwise, per entry,
    /// one path reconstruction and one query of the store, [`IN_FLIGHT`] at a time. Each query's
    /// locks are dropped once checked, so a round holds the locks of at most [`IN_FLIGHT`] queries
    /// at once, and appends at most one holder per entry. Boxed once per round, so that its future
    /// proves `Send` for what it borrows, which the stream's task needs.
    fn legacy_holders<'a>(
        &'a self,
        store: Option<&'a dyn LockStore>,
        repository: RepositoryId,
        indices: std::ops::Range<usize>,
        scope: ScopeId,
        scopes: &'a mut Vec<(BranchId, bool)>,
        holders: &'a mut LegacyHolders,
    ) -> Pin<Box<dyn Future<Output = Result<(), Status>> + Send + 'a>> {
        Box::pin(async move {
            let Some(store) = store else {
                return Ok(());
            };
            if indices.is_empty()
                || !store
                    .holds_any(repository)
                    .await
                    .map_err(|error| handle_lock_error(&error))?
            {
                return Ok(());
            }
            let mut queries = std::pin::pin!(
                futures::stream::iter(indices)
                    .map(|index| async move {
                        let path = self.path(index).await?;
                        let hash = lore_storage::hash::hash_slice(path.as_bytes());
                        let locks = store
                            .query_locks(LockQuery::HashRepository(hash, repository))
                            .await
                            .map_err(|error| handle_lock_error(&error))?;
                        Ok::<_, Status>((index, locks))
                    })
                    .buffer_unordered(IN_FLIGHT)
            );
            loop {
                let Some(queried) = queries.next().await else {
                    break;
                };
                let (index, mut locks) = queried?;
                #[cfg(feature = "test-util")]
                self.probe.legacy_locks(locks.len());
                for lock in &mut locks {
                    let branch = lock.resource.branch;
                    let in_scope = match scopes.binary_search_by_key(&branch, |(at, _)| *at) {
                        Ok(at) => scopes[at].1,
                        Err(at) => {
                            let in_scope =
                                scope_of_boxed(self.repository, branch).await? == Some(scope);
                            scopes.insert(at, (branch, in_scope));
                            in_scope
                        }
                    };
                    if in_scope {
                        holders.push((index, (branch, std::mem::take(&mut lock.owner))));
                        break;
                    }
                }
            }
            Ok(())
        })
    }
}

/// The scope of `branch`, read once per branch a stream meets: boxed as a cold path, so that the
/// future of each round that reads the original lock service's locks stays small.
fn scope_of_boxed(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
) -> Pin<Box<dyn Future<Output = Result<Option<ScopeId>, Status>> + Send + '_>> {
    Box::pin(async move {
        branch::scope_of(repository.clone(), branch)
            .await
            .map_err(|error| read_status(&error))
    })
}

/// [`CaughtUpWalk::walk`] of `entries`, boxed: the walk runs only for entries whose content isn't
/// their chain latest's, once a group of them is held, a cold path, and its future boxed here
/// proves `Send` for the slices it borrows, which the stream's task needs.
fn walk_boxed<'a>(
    walk: &'a mut CaughtUpWalk,
    entries: &'a mut [WalkEntry],
    results: &'a mut Vec<Walked>,
) -> Pin<Box<dyn Future<Output = Result<(), StateError>> + Send + 'a>> {
    Box::pin(walk.walk(entries, results))
}

/// `request`, with its [`LockHook`] in its extensions where a `Lock` hook is registered. The
/// transaction it opens reports to that hook as it ends ([`Acquisition::notify`]).
pub(super) fn with_lock_hook<S>(
    mut request: tonic::Request<S>,
    dispatcher: &Arc<HookDispatcher>,
) -> tonic::Request<S> {
    if let Some(hook) = LockHook::of_request(dispatcher, &request) {
        request.extensions_mut().insert(hook);
    }
    request
}

/// Opens an `Acquire` stream: reads `Open`, and refuses the stream, before anything else, where
/// the service runs as many as it takes, with `RESOURCE_EXHAUSTED` and no reason, a throttle;
/// otherwise authorizes `Open`, pins the branch's latest revision, and runs the rest of the stream
/// as a task of its own, which the response stream reads from. A stream that hasn't sent `Open`
/// holds no place among the streams the service runs.
///
/// The task outlives the handler, since it feeds the response stream, so it is a guarded task:
/// the server's shutdown joins it, its cancel and its notification included, before the runtime
/// stops. The server's shutdown signal ends a stream with `UNAVAILABLE` where it waits for its
/// client, as it next reads a message, or before it confirms, so the shutdown waits for no
/// stream's idle timeout; a stream that confirmed keeps its locks, and the status then replaces
/// `Confirmed` where the stream couldn't send it. A stream that sent `Open` and is ended at the
/// shutdown logs no warning.
pub(super) async fn handler<S>(
    shared: Arc<Shared>,
    request: tonic::Request<S>,
) -> Result<tonic::Response<AcquireStream>, Status>
where
    S: Stream<Item = Result<lock_v1::AcquireRequest, Status>> + Send + Unpin + 'static,
{
    let repository = get_repository(request.metadata())?;
    let caller = get_user_id(request.extensions());
    let correlation_id = extract_correlation_id(&request).unwrap_or_default();
    let (_metadata, extensions, requests) = request.into_parts();
    let execution = setup_execution(module_path!(), correlation_id, caller.clone());
    LORE_CONTEXT
        .scope(execution, async move {
            let mut requests = Box::pin(until_request_cancelled(requests));
            let open = first_open(&mut requests, &shared).await?;
            let Ok(permit) = shared.streams.clone().try_acquire_owned() else {
                shared.metrics.refused(
                    Surface::Causal,
                    TransactionEnd::StreamCapRefused,
                    open.entry_count as usize,
                );
                return Err(Status::resource_exhausted(
                    "The server runs as many lock acquisitions as it takes",
                ));
            };
            let opened_at = Instant::now();
            let (tx, rx) = mpsc::channel(RESPONSES);
            let acquisition =
                Acquisition::open(shared, extensions, repository, caller, open, tx, opened_at)
                    .await?;
            lore_spawn_guarded!(acquisition.run(requests, permit));
            Ok(tonic::Response::new(
                Box::pin(ReceiverStream::new(rx)) as AcquireStream
            ))
        })
        .await
}

/// The stream's first message, which must be `Open`, waited for no longer than the idle timeout or
/// until the server's shutdown.
async fn first_open<S>(requests: &mut Pin<Box<S>>, shared: &Shared) -> Result<lock_v1::Open, Status>
where
    S: Stream<Item = Result<lock_v1::AcquireRequest, Status>>,
{
    let deadline = Instant::now() + shared.limits.idle_timeout;
    let received = tokio::select! {
        biased;
        () = shared.shutdown.cancelled() => return Err(shutting_down()),
        received = tokio::time::timeout_at(deadline, requests.next()) => received,
    };
    match received {
        Err(_elapsed) => Err(Status::deadline_exceeded("No Open within the idle timeout")),
        Ok(Some(Ok(lock_v1::AcquireRequest {
            msg: Some(Request::Open(open)),
        }))) => Ok(open),
        Ok(Some(Err(status))) => Err(interpret_streaming_error(status)),
        Ok(_) => Err(Status::invalid_argument(
            "An Acquire stream starts with Open",
        )),
    }
}

/// The status a stream ends with at the server's shutdown, which a client can retry.
fn shutting_down() -> Status {
    Status::unavailable("The server is shutting down")
}

/// The failure of a stream the server's shutdown ended, which logs no warning.
fn shut_down() -> Failure {
    Failure {
        end: TransactionEnd::ShutDown,
        status: shutting_down(),
    }
}

/// The content of the source branch's file for some of a stream's entries: each entry's index with
/// the content, `None` where the source branch lacks the file.
type SourceContents = Vec<(usize, Option<Hash>)>;

/// What a stream that moves locks from another branch keeps: the branch, and the locks it moves.
struct Moves {
    /// The branch the locks move from.
    from: BranchId,
    /// The source branch's latest revision when the stream opened.
    pinned: Arc<State>,
    /// The user whose locks move: the caller, whoever `Open.owner` names.
    caller: Arc<str>,
    /// The lock each entry moves, by the entry's index: those granted, and those held back for the
    /// walk.
    moving: HashMap<usize, Moving>,
    /// The content of the source branch's file for each entry of the current round whose lock may
    /// move, by entry index, ascending.
    contents: SourceContents,
    /// Whether the stream takes no new lock (`Open.moves_only`).
    only: bool,
    /// The entries of a stream that takes no new lock whose lock the source branch didn't hold for
    /// the caller, by index, which the confirm names as not moved. Allocates only where there is one.
    gone: Vec<usize>,
}

/// One lock a stream moves at its confirm, as the entry's reservation found it.
struct Moving {
    /// The session the lock is in.
    transaction: TransactionId,
    /// The file's node at the source branch, at `resolved_revision`.
    node_id: NodeID,
    resolved_revision: Hash,
    /// Whether the move leaves an edit on the source branch that neither the chain latest nor the
    /// acquiring branch holds.
    unconcluded: bool,
}

impl Moves {
    /// Whether `holder` is a lock the stream moves: one the source branch holds, confirmed, for the
    /// caller.
    fn takes(&self, holder: &LockHolder) -> bool {
        holder.confirmed && holder.branch == self.from && *holder.owner == *self.caller
    }

    /// The content [`Self::contents`] holds for entry `index`, `None` where the source branch lacks
    /// the file.
    fn content(&self, index: usize) -> Option<Hash> {
        self.contents
            .binary_search_by_key(&index, |(at, _)| *at)
            .ok()
            .and_then(|at| self.contents[at].1)
    }

    /// The content of the file `holder` locks at the source branch's pinned revision, where the lock
    /// was granted on it there.
    fn recorded_content(&self, holder: &LockHolder) -> Option<Hash> {
        holder
            .granted_content
            .filter(|_| holder.resolved_revision == self.pinned.revision())
    }
}

/// Whether `content`, a file's content on a branch or `None` where the branch lacks the file, is
/// what `latest` records: its content, or, on a tombstone, also the file's absence.
fn matches_chain(content: Option<Hash>, latest: &Latest) -> bool {
    match content {
        Some(content) => content == latest.content,
        None => latest.deleted.is_some(),
    }
}

/// The source of the locks a stream that acquires for `branch`, in `scope`, moves for `caller`: the
/// branch `from`, at its latest revision now. `only` says that the stream takes no new lock.
/// Refuses `branch` itself and a branch in another scope with `FAILED_PRECONDITION` and
/// `ERROR_REASON_MOVE_SOURCE`, and a branch the repository lacks with `NOT_FOUND`; an archived
/// branch can still hold locks, so it is taken. Reads the branch's metadata, its latest revision
/// and that revision's state.
///
/// Boxed, once per stream that moves locks, so that no other stream's future holds these reads.
fn open_moves<'a>(
    repository: &'a Arc<RepositoryContext>,
    branch: BranchId,
    scope: ScopeId,
    from: BranchId,
    caller: &'a str,
    only: bool,
) -> Pin<Box<dyn Future<Output = Result<Box<Moves>, Status>> + Send + 'a>> {
    Box::pin(async move {
        let refused = |message| {
            Err(precondition(
                ErrorReason::MoveSource,
                Some("branch_from"),
                message,
            ))
        };
        if from == branch {
            return refused("The branch to move locks from is the branch that takes them");
        }
        let metadata = branch_metadata(repository, from).await?;
        let from_scope = branch::scope(&metadata, repository.id).map_err(|error| {
            Status::internal(format!("Failed to read the source branch's scope: {error}"))
        })?;
        if from_scope != scope {
            return refused("The branch to move locks from is in another scope");
        }
        let latest = branch::load_latest(repository.clone(), from)
            .await
            .map_err(|error| read_status(&error))?;
        let pinned = read_state(repository, latest).await?.ok_or_else(|| {
            Status::unavailable("The source branch's latest revision can't be read")
        })?;
        Ok(Box::new(Moves {
            from,
            pinned,
            caller: caller.into(),
            moving: HashMap::new(),
            contents: Vec::new(),
            only,
            gone: Vec::new(),
        }))
    })
}

/// Where the answers of an acquisition go.
enum Answers {
    /// To the client, through its response stream.
    Client(mpsc::Sender<Result<lock_v1::AcquireResponse, Status>>),
    /// To the call inside the server that drives the acquisition: in ascending order of file id, the
    /// last result of each file it didn't newly grant.
    Call(Vec<lock_v1::EntryResult>),
    /// Nowhere: the response stream has ended.
    Ended,
}

/// One `Acquire` stream after `Open`, or one branch's share of a call inside the server
/// ([`call`]), which "the stream" stands for below.
struct Acquisition {
    shared: Arc<Shared>,
    /// The service that asked for the acquisition.
    surface: Surface,
    repository: Arc<RepositoryContext>,
    /// The request's extensions, which answer the caller's permissions and hold the [`LockHook`]
    /// the transaction reports to, where a `Lock` hook is registered.
    extensions: Extensions,
    branch: BranchId,
    /// The scope's id as a result carries it.
    scope_bytes: Bytes,
    /// The branch's latest revision when the stream opened.
    pinned: Arc<State>,
    client_revision: Hash,
    client: ClientState,
    override_indeterminate: bool,
    /// The repository's extension list, which decides whether a file without a decision of its
    /// own is unmergeable, or `None` where the acquisition takes mergeable files too.
    unmergeable: Option<UnmergeableExtensions>,
    /// Whether the locks are for a user the caller doesn't act for by its role, so that only that
    /// user's own lock counts as already held: `Open.owner` named another user than the caller, or
    /// the original lock service asks.
    names_owner: bool,
    /// Whether the acquisition ends once its entries are reserved, for a caller that keeps its lock
    /// elsewhere: it asks no other store for their locks, and grants each whatever its chain.
    reserves_only: bool,
    /// The branch `Open.branch_from` named and the locks to move from it, where it named one.
    moves: Option<Box<Moves>>,
    /// Whether the caller may act for another user's lock, asked once where a lock needs it.
    may_act: Option<bool>,
    transaction: Transaction,
    /// The entries the transaction reserves, in ascending file id order.
    entries: Vec<Reservation>,
    /// How many of `entries` the transaction has reserved.
    reserved: usize,
    /// The entries whose last result is final and holds no reservation of the transaction: a
    /// denial, a lock the session already held, or an entry with no lock to move
    /// ([`Self::decide_gone`]).
    decided: Bits,
    /// Each entry's chain revision, where its reservation found a latest entry, by index. A later
    /// pair for an index replaces an earlier one.
    observed: Vec<(u32, Option<Hash>)>,
    /// The entries held back for the walk, an entry the branch lacks with an empty path until its
    /// group is gathered ([`WALK_PATH_BYTES`]).
    walking: Vec<WalkEntry>,
    walk: CaughtUpWalk,
    walked: Vec<Walked>,
    /// What [`reserve_all`] delivered in the current round.
    queue: Vec<Delivered>,
    /// The entries of the current round, denied or with no lock to move, whose reservations to
    /// cancel.
    to_cancel: Vec<(Hash, bool)>,
    /// Whether each branch a legacy lock named is in the scope, sorted by branch.
    legacy_scopes: Vec<(BranchId, bool)>,
    /// The holder of a lock the original lock service holds in the scope on an entry's path, by
    /// entry index, ascending.
    legacy: LegacyHolders,
    /// The file id of the last entry taken.
    last_file: Option<Context>,
    /// The entries of the round taken and not yet resolved, each file id with the client's node.
    taking: Vec<(Context, NodeID)>,
    /// The entries the client sent.
    taken: u32,
    /// The entries a confirm that failed part way had confirmed, which the stream announces as it
    /// ends ([`Self::confirmed_before_failure`]).
    partly_confirmed: Vec<usize>,
    ended: bool,
    gave_up: bool,
    /// Whether the transaction may hold the keys of decided entries again, as a yield's retry
    /// reserves every entry anew, until the round's cancel of them. Recorded as a round ends: for one
    /// dropped part way, [`Transaction::take_dropped`] answers it.
    reheld: bool,
    /// The reservations the stream keeps for entries it granted or holds for the walk.
    open_count: i64,
    /// The value of `open_count` the stream last recorded in `acquire.entries_open`.
    reported_open: i64,
    tally: Tally,
    answers: Answers,
    /// The place in the response channel kept for the status a failed stream ends with, so that
    /// the status never waits for room.
    last: Option<mpsc::OwnedPermit<Result<lock_v1::AcquireResponse, Status>>>,
    last_activity: Instant,
    opened_at: Instant,
}

impl Acquisition {
    /// Authorizes `open` for `caller`, reads what the stream decides against, and queues
    /// `Opened`.
    ///
    /// Refuses, before it reads anything, an `owner` longer than [`MAX_OWNER_BYTES`] and a
    /// `moves_only` with no `branch_from`, with `INVALID_ARGUMENT`, and an `entry_count` over the
    /// stream's cap. Refuses with
    /// `PERMISSION_DENIED` a caller without the access a push to the branch takes, and one that
    /// sets `override_indeterminate`, or an owner other than itself, without `Owner` or `Admin`,
    /// the roles asked of the authorizer only where `open` needs them, and with `NOT_FOUND` a
    /// branch the repository lacks or has archived, as a push to it is, and a `branch_from` as
    /// [`open_moves`] does. Reads the branch's metadata and name mapping, the repository's lock
    /// policy, whose failed read refuses the stream rather than read as absent, the branch's latest
    /// revision, and what [`open_moves`] reads of a `branch_from`. A read that fails answers
    /// `UNAVAILABLE`, or `RESOURCE_EXHAUSTED` where the store sheds it. Every read of the stream is
    /// strict, so that a store that fails a read fails it rather than reads as missing what it
    /// holds, which the walk would take for a revision the store no longer holds. The stream reads
    /// no linked repository: a client resolves its links before it sends an entry.
    async fn open(
        shared: Arc<Shared>,
        extensions: Extensions,
        repository_id: RepositoryId,
        caller: String,
        open: lock_v1::Open,
        tx: mpsc::Sender<Result<lock_v1::AcquireResponse, Status>>,
        opened_at: Instant,
    ) -> Result<Self, Status> {
        let branch = context_field(&open.branch, "branch")?;
        if open.owner.len() > MAX_OWNER_BYTES {
            return Err(malformed(
                ErrorReason::InvalidFormat,
                "owner",
                format!("owner must be at most {MAX_OWNER_BYTES} bytes"),
            ));
        }
        let client_revision = match open.revision.len() {
            0 => Hash::default(),
            len if len == size_of::<Hash>() => Hash::from(&open.revision[..]),
            _ => {
                return Err(malformed(
                    ErrorReason::InvalidFormat,
                    "revision",
                    format!("revision must be empty or {} bytes", size_of::<Hash>()),
                ));
            }
        };
        let from = (!open.branch_from.is_empty())
            .then(|| context_field(&open.branch_from, "branch_from"))
            .transpose()?;
        if open.moves_only && from.is_none() {
            return Err(malformed(
                ErrorReason::MissingRequiredField,
                "branch_from",
                "moves_only needs branch_from".to_string(),
            ));
        }
        let cap = shared.limits.max_entries.get();
        if open.entry_count > cap {
            shared.metrics.refused(
                Surface::Causal,
                TransactionEnd::EntryCapRefused,
                open.entry_count as usize,
            );
            return Err(entry_cap_refusal(cap));
        }
        let access = PushAccess::of(&shared.authorizer, &extensions, repository_id).await?;
        let names_owner = !open.owner.is_empty() && open.owner != caller;
        if (open.override_indeterminate || names_owner)
            && !is_elevated(&shared.authorizer, &extensions, repository_id).await?
        {
            return Err(Status::permission_denied(
                "Overriding INDETERMINATE and naming another user as the owner take Owner or Admin",
            ));
        }
        let repository = strict_view(
            &shared.immutable_store,
            &shared.mutable_store,
            repository_id,
        );
        let metadata = branch_metadata(&repository, branch).await?;
        check_push_access(&metadata, access)?;
        ensure_name_maps_to_branch(
            repository.clone(),
            branch,
            branch::name(&metadata).unwrap_or_default(),
        )
        .await
        .map_err(|status| match status.code() {
            Code::AlreadyExists => Status::not_found("The branch is archived"),
            _ => internal_as_unavailable(status),
        })?;
        let scope = branch::scope(&metadata, repository_id).map_err(|error| {
            Status::internal(format!("Failed to read the branch's scope: {error}"))
        })?;
        let unmergeable = lock_policy(repository.clone())
            .await
            .map_err(internal_as_unavailable)?
            .extensions;
        let latest = branch::load_latest(repository.clone(), branch)
            .await
            .map_err(|error| read_status(&error))?;
        let pinned = read_state(&repository, latest)
            .await?
            .ok_or_else(|| Status::unavailable("The branch's latest revision can't be read"))?;
        let moves = match from {
            Some(from) => {
                let only = open.moves_only;
                Some(open_moves(&repository, branch, scope, from, &caller, only).await?)
            }
            None => None,
        };
        let owner: Arc<str> = if names_owner {
            open.owner.into()
        } else {
            caller.into()
        };
        let transaction = Transaction::new(
            TransactionId::now(),
            branch,
            owner,
            repository_id,
            scope,
            shared.limits.bounds.clone(),
        );
        let transaction = if open.moves_only {
            transaction.with_final_conflicts()
        } else {
            transaction
        };
        let opened = lock_v1::AcquireResponse {
            msg: Some(Response::Opened(lock_v1::Opened {
                transaction_id: Bytes::copy_from_slice(transaction.id.as_bytes()),
            })),
        };
        tx.try_send(Ok(opened))
            .map_err(|_full| Status::internal("The response stream refused Opened"))?;
        Ok(Self {
            extensions,
            client_revision,
            override_indeterminate: open.override_indeterminate,
            unmergeable: Some(unmergeable),
            names_owner,
            moves,
            last: tx.clone().try_reserve_owned().ok(),
            opened_at,
            ..Self::new(shared, repository, pinned, transaction, Answers::Client(tx))
        })
    }

    /// An acquisition by `transaction` that has taken no entry, against `pinned`, the latest revision
    /// of its branch: for the causal lock service, of mergeable files too, with nothing else that
    /// `Open` names.
    fn new(
        shared: Arc<Shared>,
        repository: Arc<RepositoryContext>,
        pinned: Arc<State>,
        transaction: Transaction,
        answers: Answers,
    ) -> Self {
        let now = Instant::now();
        Self {
            walk: CaughtUpWalk::new(repository.clone(), pinned.clone()),
            surface: Surface::Causal,
            repository,
            extensions: Extensions::new(),
            branch: transaction.holder,
            scope_bytes: Bytes::copy_from_slice(transaction.scope.data()),
            pinned,
            client_revision: Hash::default(),
            client: ClientState::new(),
            override_indeterminate: false,
            unmergeable: None,
            names_owner: false,
            reserves_only: false,
            moves: None,
            may_act: None,
            transaction,
            entries: Vec::new(),
            reserved: 0,
            decided: Bits::default(),
            observed: Vec::new(),
            walking: Vec::new(),
            walked: Vec::new(),
            queue: Vec::new(),
            to_cancel: Vec::new(),
            legacy_scopes: Vec::new(),
            legacy: Vec::new(),
            last_file: None,
            taking: Vec::new(),
            taken: 0,
            partly_confirmed: Vec::new(),
            ended: false,
            gave_up: false,
            reheld: false,
            open_count: 0,
            reported_open: 0,
            tally: Tally::default(),
            answers,
            last: None,
            last_activity: now,
            opened_at: now,
            shared,
        }
    }

    /// Serves the stream to its end, then cancels every key the store may hold for the transaction
    /// unless it confirmed, ends the response stream with the failure where it failed, records the
    /// stream's metrics, and announces the locks it took ([`Self::notify`]). The cancel precedes the
    /// failure, so a client that retries on it doesn't meet the reservations of the stream it
    /// retries. The stream keeps its permit until it has sent the notification, which reads its
    /// entries.
    async fn run<S>(mut self, mut requests: Pin<Box<S>>, permit: OwnedSemaphorePermit)
    where
        S: Stream<Item = Result<lock_v1::AcquireRequest, Status>>,
    {
        let served = self.serve(&mut requests).await;
        drop(requests);
        let (end, confirmed, failed) = match served {
            Ok(End::Confirmed(confirmed)) => (TransactionEnd::Confirmed, confirmed, None),
            Ok(End::GaveUp | End::Closed) => (TransactionEnd::Cancelled, Vec::new(), None),
            Err(failure) => (
                failure.end,
                std::mem::take(&mut self.partly_confirmed),
                Some(failure.status),
            ),
        };
        if end != TransactionEnd::Confirmed {
            self.cancel_remaining().await;
        }
        if let Some(status) = failed {
            if end != TransactionEnd::ShutDown {
                log_server_error(&status);
            }
            self.send_failure(status);
        }
        self.record_end(end);
        #[cfg(feature = "test-util")]
        {
            self.shared.probe.walk_held(self.walk.peak_held_blocks());
            self.shared
                .probe
                .kept(self.taken as usize, self.entry_bytes());
        }
        self.answers = Answers::Ended;
        drop(self.last.take());
        if !confirmed.is_empty() {
            outliving_request(self.notify(confirmed)).await;
        }
        drop(permit);
    }

    /// Records that the acquisition ended as `end`, keeping no reservation, and what it counted.
    fn record_end(&mut self, end: TransactionEnd) {
        self.open_count = 0;
        self.report_open();
        self.shared.metrics.acquisition(
            self.surface,
            self.transaction.scope.to_string(),
            end,
            self.taken as usize,
            self.opened_at.elapsed(),
            &self.tally,
        );
    }

    /// Reads the client's messages and answers them until the stream confirms, closes or fails.
    /// A second `Open` or `EndOfEntries` fails the stream with `INVALID_ARGUMENT`, as does a
    /// message the stream has already received when it takes `Confirm`; the stream reads nothing
    /// after `Confirm`.
    async fn serve<S>(&mut self, requests: &mut Pin<Box<S>>) -> Result<End, Failure>
    where
        S: Stream<Item = Result<lock_v1::AcquireRequest, Status>>,
    {
        loop {
            let mut next = self.next_message(requests).await?;
            if let Next::Message(Request::Entry(entry)) = next {
                next = self.take_round(entry, requests).await?;
                self.reserve().await?;
                self.last_activity = Instant::now();
            }
            match next {
                Next::Nothing | Next::Message(Request::Entry(_)) => {}
                Next::Closed => return Ok(End::Closed),
                Next::Message(Request::EndOfEntries(_)) if self.ended => {
                    return Err(
                        Status::invalid_argument("EndOfEntries is sent at most once").into(),
                    );
                }
                Next::Message(Request::EndOfEntries(_)) => {
                    self.ended = true;
                    self.flush_walk().await?;
                    self.last_activity = Instant::now();
                }
                Next::Message(Request::Confirm(_)) => {
                    if let Some(Some(Ok(_))) = requests.next().now_or_never() {
                        return Err(Status::invalid_argument("Confirm is sent last").into());
                    }
                    return self.confirm().await;
                }
                Next::Message(Request::Open(_)) => {
                    return Err(Status::invalid_argument("Open is sent once, first").into());
                }
            }
        }
    }

    /// The client's next message, or the end of its messages. Fails with `DEADLINE_EXCEEDED`
    /// where none arrives within the idle timeout of the stream's last activity, and with
    /// `UNAVAILABLE` once the server's shutdown signal is given, in place of a message already
    /// received too.
    async fn next_message<S>(&mut self, requests: &mut Pin<Box<S>>) -> Result<Next, Failure>
    where
        S: Stream<Item = Result<lock_v1::AcquireRequest, Status>>,
    {
        let deadline = self.last_activity + self.shared.limits.idle_timeout;
        let received = tokio::select! {
            biased;
            () = self.shared.shutdown.cancelled() => return Err(shut_down()),
            received = tokio::time::timeout_at(deadline, requests.next()) => received,
        };
        match received {
            Err(_elapsed) => Err(Failure {
                end: TransactionEnd::TimedOut,
                status: Status::deadline_exceeded("No message within the idle timeout"),
            }),
            Ok(received) => self.received(received),
        }
    }

    /// What the client's stream answered: a message, or the end of its messages.
    fn received(
        &mut self,
        received: Option<Result<lock_v1::AcquireRequest, Status>>,
    ) -> Result<Next, Failure> {
        match received {
            None => Ok(Next::Closed),
            Some(Err(status)) => Err(interpret_streaming_error(status).into()),
            Some(Ok(request)) => {
                self.last_activity = Instant::now();
                match request.msg {
                    Some(message) => Ok(Next::Message(message)),
                    None => {
                        Err(Status::invalid_argument("An AcquireRequest names no message").into())
                    }
                }
            }
        }
    }

    /// Takes `first` and the entries the client sent after it that the stream has received, up
    /// to [`ROUND`] in all, and answers the message that followed them, where one did.
    async fn take_round<S>(
        &mut self,
        first: lock_v1::Entry,
        requests: &mut Pin<Box<S>>,
    ) -> Result<Next, Failure>
    where
        S: Stream<Item = Result<lock_v1::AcquireRequest, Status>>,
    {
        self.take(first).await?;
        let mut next = Next::Nothing;
        for _ in 1..ROUND {
            let Some(received) = requests.next().now_or_never() else {
                break;
            };
            match self.received(received)? {
                Next::Message(Request::Entry(entry)) => self.take(entry).await?,
                other => {
                    next = other;
                    break;
                }
            }
        }
        self.resolve_taken().await?;
        Ok(next)
    }

    /// Takes one entry: checks it against the end of the entries, the cap and the order of file
    /// ids, a 16-byte compare with the previous entry's, and queues it for resolution, or answers
    /// it as contention where the transaction gave up.
    async fn take(&mut self, entry: lock_v1::Entry) -> Result<(), Failure> {
        if self.ended {
            return Err(precondition(
                ErrorReason::EntryAfterEnd,
                None,
                "An Entry was sent after EndOfEntries",
            )
            .into());
        }
        let cap = self.shared.limits.max_entries.get();
        if self.taken >= cap {
            return Err(Failure {
                end: TransactionEnd::EntryCapRefused,
                status: entry_cap_refusal(cap),
            });
        }
        self.taken += 1;
        let file = context_field(&entry.file_id, "file_id")?;
        if self.last_file.is_some_and(|last| file <= last) {
            return Err(Failure {
                end: TransactionEnd::OrderRejected,
                status: precondition(
                    ErrorReason::KeyOrder,
                    Some("file_id"),
                    "Entries must be sent in ascending file id order",
                ),
            });
        }
        self.last_file = Some(file);
        if self.gave_up {
            return self.send_result(contention(file, None)).await;
        }
        self.taking.push((file, entry.node_id));
        Ok(())
    }

    /// Resolves the entries taken in this round, [`IN_FLIGHT`] at a time, and adds each to the
    /// transaction's entries, in the order taken, or answers it where it holds no reservation to
    /// take.
    async fn resolve_taken(&mut self) -> Result<(), Failure> {
        if self.taking.is_empty() {
            return Ok(());
        }
        let mut taking = std::mem::take(&mut self.taking);
        let resolved = self.resolve_all(&taking).await?;
        for (&(file, _), resolved) in taking.iter().zip(&resolved) {
            let reservation = match *resolved {
                Resolved::Missing => {
                    self.send_result(entry_result(file, Outcome::NotInBranch))
                        .await?;
                    continue;
                }
                Resolved::Mergeable => {
                    self.send_result(entry_result(file, Outcome::NotUnmergeable))
                        .await?;
                    continue;
                }
                Resolved::Held { node, content } => Reservation {
                    key: entry_key(self.transaction.repository, self.transaction.scope, file),
                    file,
                    granted_content: Some(content),
                    node_id: node,
                    resolved_revision: self.pinned.revision(),
                },
                Resolved::Removed { node } => Reservation {
                    key: entry_key(self.transaction.repository, self.transaction.scope, file),
                    file,
                    granted_content: None,
                    node_id: node,
                    resolved_revision: self.client_revision,
                },
            };
            self.entries.push(reservation);
        }
        taking.clear();
        self.taking = taking;
        Ok(())
    }

    /// [`Self::resolve`] of each of `taking`, [`IN_FLIGHT`] at a time, in order. Boxed once per
    /// round, so that its future proves `Send` for what it borrows, which the stream's task needs.
    fn resolve_all<'a>(
        &'a self,
        taking: &'a [(Context, NodeID)],
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Resolved>, Status>> + Send + 'a>> {
        Box::pin(
            futures::stream::iter(taking)
                .map(|&(file, node)| self.resolve(file, node))
                .buffered(IN_FLIGHT)
                .try_collect(),
        )
    }

    /// Where the file `file`, the client's node `node`, stands at the pinned latest revision: the
    /// node there where it is the file, and otherwise the node at the path the file had in the
    /// client's revision, where that revision holds it at `node`; mergeable where it isn't
    /// unmergeable in the revision that holds it.
    async fn resolve(&self, file: Context, node: NodeID) -> Result<Resolved, Status> {
        if let Some(found) = file_node(&self.pinned, &self.repository, node, file).await? {
            return self.held(&self.pinned, node, &found).await;
        }
        Box::pin(self.resolve_by_path(file, node)).await
    }

    /// [`Self::resolve`] of a file that isn't node `node` at the pinned latest revision. Its caller
    /// boxes it, a cold path, as a file keeps its node across most revisions.
    async fn resolve_by_path(&self, file: Context, node: NodeID) -> Result<Resolved, Status> {
        let Some(client) = self.client_state().await? else {
            return Ok(Resolved::Missing);
        };
        let Some(record) = file_node(&client, &self.repository, node, file).await? else {
            return Ok(Resolved::Missing);
        };
        let path = match client.node_path(self.repository.clone(), node).await {
            Ok(path) => path,
            Err(error) if is_gone(&error) => return Ok(Resolved::Missing),
            Err(error) => return Err(read_status(&error)),
        };
        if let Some((at, found)) = file_at_path(&self.pinned, &self.repository, &path, file).await?
        {
            return self.held(&self.pinned, at, &found).await;
        }
        if !self.unmergeable(&client, node, &record).await? {
            return Ok(Resolved::Mergeable);
        }
        Ok(Resolved::Removed { node })
    }

    /// The file `record`, node `node` of the pinned `state`, as held, or as mergeable where it
    /// isn't unmergeable there.
    async fn held(&self, state: &State, node: NodeID, record: &Node) -> Result<Resolved, Status> {
        if !self.unmergeable(state, node, record).await? {
            return Ok(Resolved::Mergeable);
        }
        Ok(Resolved::Held {
            node,
            content: record.address.hash,
        })
    }

    /// Whether the acquisition takes the file `record`, node `node` of `state`: any file where it
    /// takes mergeable ones, and otherwise one that is unmergeable by its own decision, or else by
    /// the repository's extension list `Open` read, which costs one read of its name where the list
    /// isn't empty.
    async fn unmergeable(
        &self,
        state: &State,
        node: NodeID,
        record: &Node,
    ) -> Result<bool, Status> {
        let Some(extensions) = &self.unmergeable else {
            return Ok(true);
        };
        unmergeable::decide(state, &self.repository, node, record, extensions)
            .await
            .map(|decided| decided.unmergeable)
            .map_err(|error| read_status(&error))
    }

    /// The client's revision, read on first use, and `None` where the client named none, named
    /// the pinned revision, or named one the store doesn't hold.
    async fn client_state(&self) -> Result<Option<Arc<State>>, Status> {
        self.client
            .get_or_try_init(|| async {
                if self.client_revision.is_zero() || self.client_revision == self.pinned.revision()
                {
                    return Ok(None);
                }
                read_state(&self.repository, self.client_revision).await
            })
            .await
            .cloned()
    }

    /// The stream's view for reading its entries' paths.
    fn paths(&self) -> Paths<'_> {
        Paths {
            entries: &self.entries,
            pinned: &self.pinned,
            client: &self.client,
            repository: &self.repository,
            #[cfg(feature = "test-util")]
            probe: &self.shared.probe,
        }
    }

    /// Reserves the entries the transaction hasn't reserved yet, with those of its earlier rounds,
    /// and decides each entry whose outcome the round delivered. Cancels the reservations of the
    /// round's denials and of its entries with no lock to move, and every reservation of a decided
    /// entry where the transaction yielded and reserved it again. Where the transaction gave up,
    /// which leaves it holding nothing, reports each entry without a final result, or whose last
    /// outcome reserved its key, as contention, or, where no entry's last outcome waits on another
    /// transaction's reservation, as none does in a stream that takes no new lock, fails with
    /// `DEADLINE_EXCEEDED`; where the round delivered a store failure, such as a throttle, it fails
    /// with that failure instead, either way answering none of the round's entries
    /// ([`Self::end_given_up`]). A round that gave up leaves the walk to [`Self::give_up`].
    async fn reserve(&mut self) -> Result<(), Failure> {
        let round = self.entries.len() - self.reserved;
        if round == 0 {
            return Ok(());
        }
        let started = Instant::now();
        let Transaction {
            repository, scope, ..
        } = self.transaction;
        let paths = Paths {
            entries: &self.entries,
            pinned: &self.pinned,
            client: &self.client,
            repository: &self.repository,
            #[cfg(feature = "test-util")]
            probe: &self.shared.probe,
        };
        let queue = &mut self.queue;
        let mut failed = false;
        let legacy_from = self.legacy.len();
        let legacy = self.shared.legacy.as_deref();
        let (reserved, locked) = futures::join!(
            reserve_all(
                &self.shared.causal,
                &mut self.transaction,
                &self.entries,
                |index, outcome| {
                    let store_failure = matches!(outcome, Err(ReservationFailure::Store(_)));
                    if !(store_failure && failed) {
                        failed |= store_failure;
                        queue.push(Delivered::of(index, outcome));
                    }
                    std::future::ready(())
                },
            ),
            paths.legacy_holders(
                legacy.filter(|_| !self.reserves_only),
                repository,
                self.reserved..self.entries.len(),
                scope,
                &mut self.legacy_scopes,
                &mut self.legacy,
            ),
        );
        let yielded = self.transaction.take_dropped();
        self.reserved = self.entries.len();
        self.reheld |= yielded;
        let reserved = reserved.map_err(|error| Failure::from(handle_lock_error(&error)))?;
        locked?;
        self.legacy[legacy_from..].sort_unstable_by_key(|(index, _)| *index);
        let gave_up = matches!(reserved, Reserved::GaveUp(_));
        if gave_up {
            self.keep_last_unreserved();
            if failed || self.only_moves() || !self.queue.iter().any(Delivered::waits) {
                return Err(self.end_given_up());
            }
        }
        self.find_source_contents().await?;
        self.decide_round(yielded && !gave_up).await?;
        if yielded {
            self.keep_last_observed();
        }
        if gave_up {
            self.give_up().await?;
        } else if yielded {
            self.cancel_decided_held().await?;
        } else {
            self.cancel_denied().await?;
        }
        if self.walking.len() >= WALK_GROUP && !matches!(self.answers, Answers::Call(_)) {
            self.flush_walk().await?;
        }
        self.report_open();
        self.shared
            .metrics
            .batch(self.surface, round, started.elapsed());
        Ok(())
    }

    /// Finds, for a stream that moves locks, the source branch's content of each file whose lock the
    /// round found it holding for the caller, into [`Moves::contents`]: what the lock records, with
    /// no read, or else what [`Self::read_source_contents`] reads.
    async fn find_source_contents(&mut self) -> Result<(), Failure> {
        let Some(moves) = &self.moves else {
            return Ok(());
        };
        let mut contents = self.read_source_contents(moves).await?;
        contents
            .extend(self.movable(moves).filter_map(|(index, holder)| {
                Some((index, Some(moves.recorded_content(holder)?)))
            }));
        contents.sort_unstable_by_key(|(index, _)| *index);
        if let Some(moves) = &mut self.moves {
            moves.contents = contents;
        }
        Ok(())
    }

    /// Each entry whose lock the round found the source branch holding for the caller, with that
    /// lock.
    fn movable<'a>(
        &'a self,
        moves: &'a Moves,
    ) -> impl Iterator<Item = (usize, &'a LockHolder)> + 'a {
        self.queue.iter().filter_map(|delivered| match delivered {
            Delivered::Conflict(index, conflict) if moves.takes(&conflict.holder) => {
                Some((*index, &conflict.holder))
            }
            _ => None,
        })
    }

    /// The source branch's content of each file whose lock doesn't record it, [`IN_FLIGHT`] at a
    /// time ([`Self::source_content`]). Boxed once per round of a stream that moves locks, so that
    /// its future proves `Send` for what it borrows, which the stream's task needs.
    fn read_source_contents<'a>(
        &'a self,
        moves: &'a Moves,
    ) -> Pin<Box<dyn Future<Output = Result<SourceContents, Status>> + Send + 'a>> {
        let unrecorded = self
            .movable(moves)
            .filter(|(_, holder)| moves.recorded_content(holder).is_none());
        Box::pin(
            futures::stream::iter(unrecorded)
                .map(move |(index, holder)| async move {
                    let content = self.source_content(moves, index, holder.node_id).await?;
                    Ok((index, content))
                })
                .buffer_unordered(IN_FLIGHT)
                .try_collect(),
        )
    }

    /// The content of entry `index`'s file at the source branch's pinned revision, and `None` where
    /// the branch lacks the file there: that of `node`, the node its lock records, one node read,
    /// or, where that isn't the file, of the node at the path the entry's file has.
    async fn source_content(
        &self,
        moves: &Moves,
        index: usize,
        node: NodeID,
    ) -> Result<Option<Hash>, Status> {
        let file = self.entries[index].file;
        if let Some(found) = file_node(&moves.pinned, &self.repository, node, file).await? {
            return Ok(Some(found.address.hash));
        }
        let path = self.paths().path(index).await?;
        Ok(file_at_path(&moves.pinned, &self.repository, &path, file)
            .await?
            .map(|(_, found)| found.address.hash))
    }

    /// Decides each outcome the round delivered, in the order delivered, so that a later outcome
    /// for an entry replaces an earlier one. Where the transaction `yielded`, an entry it decided
    /// again leaves the walk, and its chain revision is replaced whatever its chain.
    async fn decide_round(&mut self, yielded: bool) -> Result<(), Failure> {
        let mut queue = std::mem::take(&mut self.queue);
        let superseded = if yielded {
            self.leave_walk(&queue)
        } else {
            Bits::default()
        };
        queue.reverse();
        let mut position = 0;
        loop {
            let Some(delivered) = queue.pop() else {
                break;
            };
            let walking = self.walking.len();
            match delivered {
                Delivered::Failed(status) => return Err(status.into()),
                Delivered::Reserved(index, chain) => {
                    if !yielded {
                        self.open_count += 1;
                    }
                    self.decide_reserved(index, chain, yielded).await?;
                }
                Delivered::Conflict(index, conflict) => {
                    self.decide_conflict(index, &conflict).await?;
                }
            }
            if superseded.get(position) {
                self.walking.truncate(walking);
            }
            position += 1;
        }
        self.queue = queue;
        Ok(())
    }

    /// Takes every entry `queue` delivers out of the walk, in one pass over the walk, and returns
    /// the positions in `queue` of the deliveries a later delivery of the same entry replaces,
    /// whose own place in the walk [`Self::decide_round`] drops again. Allocates a bit per entry
    /// and a bit per delivery, once per round after a yield.
    fn leave_walk(&mut self, queue: &[Delivered]) -> Bits {
        let (delivered, superseded) = superseded(queue);
        self.walking
            .retain(|walking| !delivered.get(walking.index as usize));
        superseded
    }

    /// Keeps, of the round's deliveries once the transaction gave up, only each entry's last, and
    /// drops the reservations among them, whose keys the give-up released. An entry whose last
    /// delivery is such a reservation holds nothing, so its decision is cleared, and
    /// [`Self::give_up`] reports it as contention with no holder, which replaces the result an
    /// earlier round sent for it, a grant of a lock the session already held included. A bit per
    /// entry and per delivery, allocated only where the transaction gives up.
    fn keep_last_unreserved(&mut self) {
        let (_, superseded) = superseded(&self.queue);
        let decided = &mut self.decided;
        let mut position = 0;
        self.queue.retain(|delivered| {
            let last = !superseded.get(position);
            position += 1;
            match delivered {
                Delivered::Reserved(index, _) => {
                    if last {
                        decided.clear(*index);
                    }
                    false
                }
                _ => last,
            }
        });
    }

    /// Decides entry `index`, whose key the transaction reserved and which holds `chain`, as
    /// [`Self::decide_chain`] does, and keeps the chain's revision for the confirm. A stream that
    /// takes no new lock keeps no such reservation: the entry has no lock to move
    /// ([`Self::decide_gone`]), and its reservation is queued for the round's cancel.
    async fn decide_reserved(
        &mut self,
        index: usize,
        chain: Chain,
        yielded: bool,
    ) -> Result<(), Failure> {
        self.stop_moving(index);
        if self.only_moves() {
            self.drop_reserved(index, chain != Chain::None);
            return self.decide_gone(index).await;
        }
        let latest = match &chain {
            Chain::Latest(latest) => Some(latest.revision),
            Chain::None | Chain::Pending => None,
        };
        if latest.is_some() || yielded {
            self.observed.push((index as u32, latest));
        }
        self.decide_chain(index, &chain).await
    }

    /// Decides entry `index`, whose key the transaction reserved or whose lock it moves, and which
    /// holds `chain`: denied where the original lock service holds a lock on its path in the scope,
    /// granted where its file has no chain latest or holds the chain latest's content, not in the
    /// branch where the branch lacks the file and the chain has no tombstone, and otherwise held
    /// back for the walk, with no path where the branch lacks the file ([`WALK_PATH_BYTES`]). An
    /// acquisition that only reserves grants it whatever its chain.
    async fn decide_chain(&mut self, index: usize, chain: &Chain) -> Result<(), Failure> {
        self.decided.clear(index);
        if self.reserves_only {
            return self.grant(index, None, None).await;
        }
        let found_chain = *chain != Chain::None;
        let entry = &self.entries[index];
        let (file, granted_content) = (entry.file, entry.granted_content);
        if let Some(holder) = self.legacy_holder(index) {
            let result = contention(file, Some(holder));
            return self.deny(index, found_chain, result).await;
        }
        let Chain::Latest(latest) = chain else {
            if granted_content.is_some() {
                return self.grant(index, None, None).await;
            }
            let result = entry_result(file, Outcome::NotInBranch);
            return self.deny(index, found_chain, result).await;
        };
        if let Some(relation) = relation_without_walk(granted_content, latest) {
            return self.decide_relation(index, relation, latest).await;
        }
        let presence = match granted_content {
            Some(content) => Presence::Held {
                node: self.entries[index].node_id,
                content,
            },
            None => Presence::Removed {
                path: String::new(),
            },
        };
        self.walking.push(WalkEntry {
            index: index as u32,
            file,
            presence,
            latest: *latest,
        });
        Ok(())
    }

    /// The branch and owner of the lock the original lock service holds in the scope on entry
    /// `index`'s path, where it holds one: one binary search.
    fn legacy_holder(&self, index: usize) -> Option<(BranchId, &str)> {
        self.legacy
            .binary_search_by_key(&index, |(at, _)| *at)
            .ok()
            .map(|at| {
                let (branch, owner) = &self.legacy[at].1;
                (*branch, owner.as_str())
            })
    }

    /// Whether the stream takes no new lock, and only moves those of the source branch.
    fn only_moves(&self) -> bool {
        self.moves.as_ref().is_some_and(|moves| moves.only)
    }

    /// Decides entry `index` of a stream that takes no new lock, whose lock the source branch
    /// doesn't hold for the caller: granted as moved, so that a client that confirms only where
    /// every entry is granted moves the others, and kept for the confirm to name as not moved.
    async fn decide_gone(&mut self, index: usize) -> Result<(), Failure> {
        self.decided.set(index);
        if let Some(moves) = &mut self.moves {
            moves.gone.push(index);
        }
        self.send_result(lock_v1::EntryResult {
            moved: true,
            ..entry_result(self.entries[index].file, Outcome::Granted)
        })
        .await
    }

    /// Queues entry `index`'s reservation, which found a chain or a pending mark where
    /// `found_chain`, for the round's cancel.
    fn drop_reserved(&mut self, index: usize, found_chain: bool) {
        self.open_count -= 1;
        self.to_cancel.push((self.entries[index].key, found_chain));
    }

    /// Takes entry `index` out of the locks the stream moves, where it moves any, and answers
    /// whether it was among them.
    fn stop_moving(&mut self, index: usize) -> bool {
        self.moves
            .as_mut()
            .is_some_and(|moves| moves.moving.remove(&index).is_some())
    }

    /// Adds the lock on entry `index`'s key that `conflict` found to the locks the stream moves,
    /// where the source branch holds it for the caller, and answers whether it did.
    fn start_moving(&mut self, index: usize, conflict: &ReservationConflict) -> bool {
        let content = self.entries[index].granted_content;
        let holder = &conflict.holder;
        let Some(moves) = self.moves.as_mut().filter(|moves| moves.takes(holder)) else {
            return false;
        };
        let source = moves.content(index);
        let unconcluded = source != content
            && !matches!(&conflict.chain, Chain::Latest(latest) if matches_chain(source, latest));
        moves.moving.insert(
            index,
            Moving {
                transaction: holder.transaction,
                node_id: holder.node_id,
                resolved_revision: holder.resolved_revision,
                unconcluded,
            },
        );
        true
    }

    /// Decides entry `index`, whose key `conflict`'s lock holds: as [`Self::decide_chain`] decides
    /// it where the stream moves the lock ([`Moves`]); granted as the session already held,
    /// `already_held` and with nothing written, with the off-protocol edit the key's chain latest
    /// records, where the lock is confirmed and the branch holds it for the user the locks are
    /// held for, or for another user where `Open.owner` named no other user than the caller and
    /// the caller may act for that user's lock; and otherwise contention naming the lock's holder.
    /// A stream that takes no new lock grants so only a lock held for the caller, whose lock stays
    /// the caller's as it moves, and decides any other as one with no lock to move
    /// ([`Self::decide_gone`]). It asks the authorizer nothing here, nor does a stream whose
    /// `Open.owner` named another user.
    async fn decide_conflict(
        &mut self,
        index: usize,
        conflict: &ReservationConflict,
    ) -> Result<(), Failure> {
        self.stop_moving(index);
        if self.start_moving(index, conflict) {
            return self.decide_chain(index, &conflict.chain).await;
        }
        let holder = &conflict.holder;
        self.decided.set(index);
        let file = self.entries[index].file;
        let regranted = holder.confirmed
            && holder.branch == self.branch
            && match &self.moves {
                Some(moves) if moves.only => *holder.owner == *moves.caller,
                _ => {
                    *holder.owner == *self.transaction.owner
                        || (!self.names_owner && self.may_act().await?)
                }
            };
        if !regranted && self.only_moves() {
            return self.decide_gone(index).await;
        }
        let result = if regranted {
            let off_protocol = match &conflict.chain {
                Chain::Latest(latest) => off_protocol(latest),
                Chain::None | Chain::Pending => None,
            };
            lock_v1::EntryResult {
                already_held: true,
                off_protocol,
                ..entry_result(file, Outcome::Granted)
            }
        } else {
            contention(file, Some((holder.branch, &holder.owner)))
        };
        self.send_result(result).await
    }

    /// Decides entry `index` by the `relation` of its file's history to `latest`, the chain latest
    /// its reservation found.
    ///
    /// A behind or indeterminate entry is granted with the denial strict chain enforcement would
    /// return in `strict_outcome`, and counted in `advisory.allowed`, as advisory enforcement
    /// grants it; an indeterminate entry under `override_indeterminate` is granted as strict
    /// enforcement grants it. An entry whose branch lacks the file and carries no delete is not
    /// in the branch.
    async fn decide_relation(
        &mut self,
        index: usize,
        relation: Relation,
        latest: &Latest,
    ) -> Result<(), Failure> {
        self.shared.metrics.relation(self.surface, relation);
        let strict = match relation {
            Relation::CaughtUp | Relation::CarriesDelete | Relation::Ahead { .. } => None,
            Relation::Indeterminate { .. } if self.override_indeterminate => {
                self.tally.override_indeterminate(self.names_owner);
                None
            }
            Relation::Indeterminate { .. } => Some(Outcome::Indeterminate),
            Relation::Behind { .. } => Some(Outcome::ChainBehind),
            Relation::NotInBranch => {
                let result = entry_result(self.entries[index].file, Outcome::NotInBranch);
                return self.deny(index, true, result).await;
            }
        };
        if let Some(strict) = strict {
            self.tally.advisory(strict);
        }
        self.grant(index, Some(latest), strict).await
    }

    /// Sends entry `index`'s grant, `moved` where the stream moves its lock, with the chain
    /// latest's off-protocol edit where it records one, and with `strict`, the chain latest's
    /// revision and the scope where strict enforcement denies it.
    async fn grant(
        &mut self,
        index: usize,
        latest: Option<&Latest>,
        strict: Option<Outcome>,
    ) -> Result<(), Failure> {
        let mut result = entry_result(self.entries[index].file, Outcome::Granted);
        if let Some(moves) = &self.moves
            && let Some(moving) = moves.moving.get(&index)
        {
            result.moved = true;
            result.source_unconcluded = moving.unconcluded;
        }
        if let Some(latest) = latest {
            result.off_protocol = off_protocol(latest);
            if let Some(strict) = strict {
                result.strict_outcome = strict as i32;
                result.latest = Bytes::copy_from_slice(latest.revision.data());
                result.scope_id = self.scope_bytes.clone();
            }
        }
        self.send_result(result).await
    }

    /// Sends entry `index`'s denial `result`, and queues its reservation, which found a chain or
    /// a pending mark where `found_chain`, for the round's cancel. An entry whose lock the stream
    /// moves has no reservation: its lock stays with the source branch.
    async fn deny(
        &mut self,
        index: usize,
        found_chain: bool,
        result: lock_v1::EntryResult,
    ) -> Result<(), Failure> {
        self.decided.set(index);
        if !self.stop_moving(index) {
            self.drop_reserved(index, found_chain);
        }
        self.send_result(result).await
    }

    /// Whether the caller may act for another user's lock, asked of the authorizer once.
    async fn may_act(&mut self) -> Result<bool, Status> {
        if let Some(may_act) = self.may_act {
            return Ok(may_act);
        }
        let may_act = may_act_on_behalf(
            &self.shared.authorizer,
            &self.extensions,
            self.transaction.repository,
        )
        .await?;
        self.may_act = Some(may_act);
        Ok(may_act)
    }

    /// Walks the entries held back, in groups of at most [`WALK_GROUP`] whose paths take about
    /// [`WALK_PATH_BYTES`] at most, each in node-block order, and decides each. A group's paths are
    /// rebuilt as it is gathered and dropped once it is walked.
    async fn flush_walk(&mut self) -> Result<(), Failure> {
        if self.walking.is_empty() {
            return Ok(());
        }
        self.walked.clear();
        let mut start = 0;
        while start < self.walking.len() {
            let end = self.gather_group(start).await?;
            let group = &mut self.walking[start..end];
            #[cfg(feature = "test-util")]
            self.shared.probe.walk_group(
                group.len(),
                group.iter().map(|entry| removed_path(entry).len()).sum(),
            );
            walk_boxed(&mut self.walk, group, &mut self.walked)
                .await
                .map_err(|error| Failure::from(read_status(&error)))?;
            for entry in group {
                if let Presence::Removed { path } = &mut entry.presence {
                    *path = String::new();
                }
            }
            start = end;
        }
        self.walking.sort_unstable_by_key(|entry| entry.index);
        let walked = std::mem::take(&mut self.walked);
        for found in &walked {
            let Ok(at) = self
                .walking
                .binary_search_by_key(&found.index, |entry| entry.index)
            else {
                continue;
            };
            let latest = self.walking[at].latest;
            self.decide_relation(found.index as usize, found.relation, &latest)
                .await?;
        }
        self.walked = walked;
        self.walking.clear();
        self.cancel_denied().await?;
        Ok(())
    }

    /// Gathers the walk group of the entries held back from `start`: rebuilds the path of each
    /// entry the branch lacks, up to [`WALK_GROUP`] entries or until the paths reach
    /// [`WALK_PATH_BYTES`], and answers where the group ends.
    async fn gather_group(&mut self, start: usize) -> Result<usize, Failure> {
        let mut bytes = 0;
        let mut end = start;
        while end < self.walking.len() && end - start < WALK_GROUP && bytes < WALK_PATH_BYTES {
            if matches!(self.walking[end].presence, Presence::Removed { .. }) {
                let path = self.paths().path(self.walking[end].index as usize).await?;
                bytes += path.len();
                self.walking[end].presence = Presence::Removed { path };
            }
            end += 1;
        }
        Ok(end)
    }

    /// The contention of entry `index` once the transaction gave up: naming the holder of the lock
    /// the original lock service holds on its path where there is one ([`Self::legacy_holder`]),
    /// and otherwise no holder.
    fn given_up(&self, index: usize) -> lock_v1::EntryResult {
        contention(self.entries[index].file, self.legacy_holder(index))
    }

    /// Ends a transaction that gave up, which holds nothing: reports each entry that has no
    /// final result as contention ([`Self::given_up`]), so that every grant sent before is
    /// replaced. The entries it delivered as still waiting on another transaction already name
    /// that transaction's holder.
    async fn give_up(&mut self) -> Result<(), Failure> {
        self.gave_up = true;
        self.walking.clear();
        self.to_cancel.clear();
        for index in 0..self.entries.len() {
            if !self.decided.get(index) {
                self.decided.set(index);
                let result = self.given_up(index);
                self.send_result(result).await?;
            }
        }
        self.open_count = 0;
        Ok(())
    }

    /// Keeps one chain revision for each entry in `observed`, the last recorded, so that the
    /// re-deliveries of a yield's retry don't grow it past one pair an entry.
    fn keep_last_observed(&mut self) {
        self.observed.reverse();
        self.observed.sort_by_key(|(index, _)| *index);
        self.observed.dedup_by_key(|(index, _)| *index);
    }

    /// Ends a transaction that gave up, which holds nothing, where no entry waits on another
    /// transaction or the round delivered a store failure, answering none of the round's entries:
    /// with the round's store failure, counted as cancelled, and otherwise with
    /// `DEADLINE_EXCEEDED`, counted as timed out.
    fn end_given_up(&mut self) -> Failure {
        self.gave_up = true;
        let failed = self.queue.drain(..).find_map(|delivered| match delivered {
            Delivered::Failed(status) => Some(status),
            _ => None,
        });
        self.walking.clear();
        self.to_cancel.clear();
        self.open_count = 0;
        match failed {
            Some(status) => Failure::from(status),
            None => Failure {
                end: TransactionEnd::TimedOut,
                status: Status::deadline_exceeded(
                    "The acquisition couldn't reserve its entries within the server's deadline",
                ),
            },
        }
    }

    /// Records in `acquire.entries_open` how the reservations the stream keeps changed since it
    /// last recorded them.
    fn report_open(&mut self) {
        self.shared
            .metrics
            .entries_open(self.surface, self.open_count - self.reported_open);
        self.reported_open = self.open_count;
    }

    /// Cancels the reservations of the round's denials and of its entries with no lock to move, in
    /// one store call. Where the cancel fails, they stay queued for [`Self::cancel_remaining`].
    async fn cancel_denied(&mut self) -> Result<(), Failure> {
        if self.to_cancel.is_empty() {
            return Ok(());
        }
        let _rollback = lore_base::cancellation::no_cancel();
        Reserve::cancel(&self.shared.causal, self.transaction.id, &self.to_cancel)
            .await
            .map_err(|error| Failure::from(handle_lock_error(&error)))?;
        self.to_cancel.clear();
        Ok(())
    }

    /// Cancels the reservation of every decided entry the transaction holds, as it holds the
    /// entries it denied again once it yields and reserves them anew, and counts again the
    /// reservations the stream keeps.
    async fn cancel_decided_held(&mut self) -> Result<(), Failure> {
        self.to_cancel.clear();
        let mut kept = 0;
        for (index, held) in self.transaction.held(&self.entries) {
            if self.decided.get(index) {
                self.to_cancel.push(held);
            } else {
                kept += 1;
            }
        }
        self.open_count = kept;
        self.cancel_denied().await?;
        self.reheld = false;
        Ok(())
    }

    /// Cancels every reservation the transaction still holds, and every key the store may hold
    /// for it although it doesn't hold the key ([`Transaction::unheld`]), as a reservation whose
    /// write the store applied and answered with a failure, in one store call, to its end whatever
    /// the request's cancellation: the end of a stream that doesn't confirm. Those keys cost one
    /// more pass over the transaction's entries, and no store call of their own. Where the last round
    /// was dropped part way, asks the transaction whether it had begun to reserve every entry again,
    /// the decided ones included, which [`Self::reserve`] records once a round ends. A failure is
    /// logged, and the reservations lapse with their lease.
    async fn cancel_remaining(&mut self) {
        let reheld = self.reheld || self.transaction.take_dropped();
        let mut held: Vec<(Hash, bool)> = self
            .transaction
            .held(&self.entries)
            .chain(self.transaction.unheld(&self.entries))
            .filter(|(index, _)| reheld || !self.decided.get(*index))
            .map(|(_, held)| held)
            .collect();
        if !reheld {
            held.append(&mut self.to_cancel);
        }
        if held.is_empty() {
            return;
        }
        let _rollback = lore_base::cancellation::no_cancel();
        if let Err(error) = Reserve::cancel(&self.shared.causal, self.transaction.id, &held).await {
            warn!(
                ?error,
                "Failed to cancel a lock acquisition's reservations; they lapse"
            );
        }
    }

    /// Confirms the transaction: walks what is held back, refuses with `BRANCH_MOVED` where a file
    /// it reserved or moves the lock of changed on the branch since `Open`, confirms every entry
    /// granted on a reservation with the chain revision its reservation found, and then moves the
    /// other locks it granted. Answers the `NotTaken` batches of the entries whose reservation
    /// lapsed or whose lock didn't move, those with no lock to move included, then `Confirmed` with
    /// their counts. The reservations go first, since they lapse and a lock the source branch holds
    /// doesn't: where their confirm fails, no lock moves. A transaction that gave up confirms
    /// nothing. Where the server's shutdown signal is given before the store's confirm starts, or
    /// before a transaction that gave up answers `Confirmed`, the stream fails with `UNAVAILABLE`,
    /// unconfirmed. A client that leaves part way doesn't undo the confirm. Where a store call of
    /// the confirm fails, the stream fails with it, and the locks it took before failing are
    /// announced as the stream ends ([`Self::confirmed_before_failure`]).
    async fn confirm(&mut self) -> Result<End, Failure> {
        if self.gave_up {
            if self.shared.shutdown.is_cancelled() {
                return Err(shut_down());
            }
            self.send(Response::Confirmed(lock_v1::Confirmed::default()))
                .await?;
            return Ok(End::GaveUp);
        }
        self.flush_walk().await?;
        self.refuse_branch_moved().await?;
        if self.shared.shutdown.is_cancelled() {
            return Err(shut_down());
        }
        let (mut indices, not_confirmed) = self.confirm_reserved().await?;
        let mut moving = self.moving();
        let mut not_moved = match self.confirm_moves(&moving).await {
            Ok(not_moved) => not_moved,
            Err(error) => {
                if let Some(moves) = &self.moves {
                    self.shared.metrics.not_moved(moves.gone.len(), 0);
                }
                self.keep_taken(&mut indices, &not_confirmed);
                self.mark_decided(&indices);
                indices.extend(self.confirmed_before_failure(moving).await);
                self.partly_confirmed = indices;
                return Err(Failure::from(handle_lock_error(&error)));
            }
        };
        self.add_gone(&mut moving, &mut not_moved);
        not_moved.sort_unstable();
        let mut answered = self
            .send_not_taken(&indices, &not_confirmed, |not_confirmed| {
                lock_v1::NotTaken {
                    not_confirmed,
                    ..Default::default()
                }
            })
            .await;
        if answered.is_ok() {
            answered = self
                .send_not_taken(&moving, &not_moved, |not_moved| lock_v1::NotTaken {
                    not_moved,
                    ..Default::default()
                })
                .await;
        }
        self.keep_taken(&mut indices, &not_confirmed);
        indices.extend(self.record_moves(moving, &not_moved));
        let confirmed = lock_v1::Confirmed {
            granted: indices.len() as u32,
            not_moved_count: not_moved.len() as u32,
            not_confirmed_count: not_confirmed.len() as u32,
        };
        self.open_count = 0;
        if answered.is_ok() {
            answered = self.send(Response::Confirmed(confirmed)).await;
        }
        if let Err(failure) = answered {
            debug!(status = ?failure.status, "The stream couldn't send Confirmed");
            self.send_failure(failure.status);
        }
        Ok(End::Confirmed(indices))
    }

    /// Confirms every entry granted on a reservation with the chain revision its reservation found.
    /// Answers the entries, in order, and the keys of those whose reservation lapsed, sorted. Where
    /// the store fails, counts each lock the confirm was to move as not moved, and keeps those it
    /// confirmed all the same for the announcement at the stream's end
    /// ([`Self::confirmed_before_failure`]).
    async fn confirm_reserved(&mut self) -> Result<(Vec<usize>, Vec<Hash>), Failure> {
        self.observed.sort_by_key(|(index, _)| *index);
        let observed = &self.observed;
        let mut indices = Vec::new();
        let confirming: Vec<(Hash, Option<Hash>)> = self
            .transaction
            .held(&self.entries)
            .filter(|(index, _)| !self.decided.get(*index))
            .map(|(index, (key, _))| {
                indices.push(index);
                let end = observed.partition_point(|(at, _)| *at as usize <= index);
                let revision = (end > 0 && observed[end - 1].0 as usize == index)
                    .then(|| observed[end - 1].1)
                    .flatten();
                (key, revision)
            })
            .collect();
        let mut not_confirmed = if confirming.is_empty() {
            Vec::new()
        } else {
            let _confirming = lore_base::cancellation::no_cancel();
            match self
                .shared
                .causal
                .confirm(self.transaction.id, &confirming)
                .await
            {
                Ok(not_confirmed) => not_confirmed,
                Err(error) => {
                    if let Some(moves) = &self.moves {
                        let moving = moves.moving.values();
                        self.shared.metrics.not_moved(
                            moving.len(),
                            moving.filter(|moving| moving.unconcluded).count(),
                        );
                    }
                    self.partly_confirmed = self.confirmed_before_failure(indices).await;
                    return Err(Failure::from(handle_lock_error(&error)));
                }
            }
        };
        not_confirmed.sort_unstable();
        Ok((indices, not_confirmed))
    }

    /// The entries whose locks the stream moves, in entry order; empty, with nothing allocated,
    /// where it moves none.
    fn moving(&self) -> Vec<usize> {
        let mut moving: Vec<usize> = self
            .moves
            .iter()
            .flat_map(|moves| moves.moving.keys().copied())
            .collect();
        moving.sort_unstable();
        moving
    }

    /// Moves the lock of each entry at `moving` to the branch, in one store call, to its end
    /// whatever the request's cancellation, and answers the keys whose lock didn't move. Makes no
    /// call where it moves none.
    async fn confirm_moves(&self, moving: &[usize]) -> Result<Vec<Hash>, LockError> {
        let Some(moves) = self.moves.as_ref().filter(|_| !moving.is_empty()) else {
            return Ok(Vec::new());
        };
        let entries: Vec<Move> = moving
            .iter()
            .map(|index| {
                let entry = &self.entries[*index];
                Move {
                    key: entry.key,
                    file: entry.file,
                    from: moves.from,
                    from_transaction: moves.moving[index].transaction,
                    granted_content: entry.granted_content,
                    node_id: entry.node_id,
                    resolved_revision: entry.resolved_revision,
                }
            })
            .collect();
        let _confirming = lore_base::cancellation::no_cancel();
        self.shared
            .causal
            .confirm_moves(
                self.transaction.id,
                self.branch,
                &moves.caller,
                self.transaction.scope,
                &entries,
            )
            .await
    }

    /// Adds each entry of [`Moves::gone`] to `moving`, and its key to `not_moved`.
    fn add_gone(&self, moving: &mut Vec<usize>, not_moved: &mut Vec<Hash>) {
        let Some(moves) = self.moves.as_ref().filter(|moves| !moves.gone.is_empty()) else {
            return;
        };
        moving.extend_from_slice(&moves.gone);
        not_moved.extend(moves.gone.iter().map(|&index| self.entries[index].key));
    }

    /// Takes out of `indices` each entry whose key `lost`, sorted, names.
    fn keep_taken(&self, indices: &mut Vec<usize>, lost: &[Hash]) {
        if !lost.is_empty() {
            indices.retain(|index| lost.binary_search(&self.entries[*index].key).is_err());
        }
    }

    /// Counts in `lock.moved` each entry at `moving` as moved, or as not moved where `not_moved`,
    /// sorted, names its key, and answers those that moved.
    fn record_moves(&self, mut moving: Vec<usize>, not_moved: &[Hash]) -> Vec<usize> {
        let Some(moves) = self.moves.as_ref().filter(|_| !moving.is_empty()) else {
            return moving;
        };
        let unconcluded = |indices: &[usize]| {
            indices
                .iter()
                .filter(|index| {
                    moves
                        .moving
                        .get(index)
                        .is_some_and(|moving| moving.unconcluded)
                })
                .count()
        };
        let (asked, asked_unconcluded) = (moving.len(), unconcluded(&moving));
        self.keep_taken(&mut moving, not_moved);
        let landed_unconcluded = unconcluded(&moving);
        let metrics = &self.shared.metrics;
        metrics.moved(moving.len(), landed_unconcluded);
        metrics.not_moved(asked - moving.len(), asked_unconcluded - landed_unconcluded);
        moving
    }

    /// The entries at `indices`, those a confirm that failed was confirming or moving, that it had
    /// taken all the same, as the store writes each key on its own: those whose lock the transaction
    /// holds confirmed, read back with one
    /// [`CausalLockStore::holders`](lore_revision::lock::causal::CausalLockStore::holders) call,
    /// which also settles a write whose outcome the failure left unknown. Marks each decided, so
    /// that the stream's end doesn't cancel it, and counts the moves asked for, those that didn't
    /// land included ([`Self::record_moves`]). A failed read is logged, counts nothing, and answers
    /// none. Runs only after a failed confirm: on `DynamoDB`, a consistent `BatchGetItem` of every
    /// key, one read unit each, and the lists of keys, of their locks and of the keys not taken.
    async fn confirmed_before_failure(&mut self, mut indices: Vec<usize>) -> Vec<usize> {
        let keys: Vec<Hash> = indices
            .iter()
            .map(|index| self.entries[*index].key)
            .collect();
        let holders = match self.shared.causal.holders(&keys).await {
            Ok(holders) => holders,
            Err(error) => {
                warn!(
                    ?error,
                    "Failed to read which locks a failed confirm took; they aren't announced"
                );
                return Vec::new();
            }
        };
        let transaction = self.transaction.id;
        let mut lost: Vec<Hash> = keys
            .into_iter()
            .zip(holders)
            .filter(|(_, holder)| {
                !holder
                    .as_ref()
                    .is_some_and(|holder| holder.confirmed && holder.transaction == transaction)
            })
            .map(|(key, _)| key)
            .collect();
        lost.sort_unstable();
        let moving = indices
            .iter()
            .copied()
            .filter(|index| self.moved(*index))
            .collect();
        self.record_moves(moving, &lost);
        self.keep_taken(&mut indices, &lost);
        self.mark_decided(&indices);
        indices
    }

    /// Marks each entry at `indices` decided.
    fn mark_decided(&mut self, indices: &[usize]) {
        for &index in indices {
            self.decided.set(index);
        }
    }

    /// Whether the stream moves entry `index`'s lock.
    fn moved(&self, index: usize) -> bool {
        self.moves
            .as_ref()
            .is_some_and(|moves| moves.moving.contains_key(&index))
    }

    /// Sends the file of each entry at `indices` whose key `lost`, sorted, names, in the messages
    /// `not_taken` makes of at most [`NOT_TAKEN_IDS`] ids each, in the order of `indices`, and none
    /// where it names no entry. Builds one message at a time, so it holds at most one message's
    /// ids.
    async fn send_not_taken(
        &mut self,
        indices: &[usize],
        lost: &[Hash],
        not_taken: fn(Vec<Bytes>) -> lock_v1::NotTaken,
    ) -> Result<(), Failure> {
        if lost.is_empty() {
            return Ok(());
        }
        let mut batch = Vec::with_capacity(lost.len().min(NOT_TAKEN_IDS));
        let mut left = lost.len();
        for &index in indices {
            let entry = &self.entries[index];
            if lost.binary_search(&entry.key).is_err() {
                continue;
            }
            batch.push(Bytes::copy_from_slice(entry.file.data()));
            left -= 1;
            if batch.len() == NOT_TAKEN_IDS || left == 0 {
                let full =
                    std::mem::replace(&mut batch, Vec::with_capacity(left.min(NOT_TAKEN_IDS)));
                self.send(Response::NotTaken(not_taken(full))).await?;
            }
        }
        Ok(())
    }

    /// The entries whose locks a confirm takes: those granted on a reservation the transaction
    /// holds, then those whose locks it moves.
    fn taking(&self) -> impl Iterator<Item = usize> + '_ {
        let moving = self.moves.iter().flat_map(|moves| moves.moving.keys());
        self.transaction
            .held(&self.entries)
            .map(|(index, _)| index)
            .filter(|index| !self.decided.get(*index))
            .chain(moving.copied())
    }

    /// Fails with `BRANCH_MOVED` where the content of a file the transaction reserved or moves the
    /// lock of differs between the pinned revision and the branch's latest revision now, or the file
    /// is in only one of them; such a file the branch only renamed passes. A transaction with no
    /// lock left to confirm or move reads nothing. Otherwise one read of the latest revision,
    /// and where it moved, the comparison of the two trees [`any_file_changed`] describes, with a
    /// bit per entry and a search of the entries, sorted by file id, per changed file.
    async fn refuse_branch_moved(&mut self) -> Result<(), Failure> {
        if self.taking().next().is_none() {
            return Ok(());
        }
        let latest = branch::load_latest(self.repository.clone(), self.branch)
            .await
            .map_err(|error| read_status(&error))?;
        if latest == self.pinned.revision() {
            return Ok(());
        }
        let current = read_state(&self.repository, latest)
            .await?
            .ok_or_else(|| Status::unavailable("The branch's latest revision can't be read"))?;
        let mut taken = Bits::default();
        for index in self.taking() {
            taken.set(index);
        }
        let entries = &self.entries;
        let moved = any_file_changed(
            self.repository.clone(),
            self.pinned.clone(),
            current,
            |file| {
                entries
                    .binary_search_by(|entry| entry.file.cmp(&file))
                    .is_ok_and(|index| taken.get(index))
            },
        )
        .await?;
        if moved {
            return Err(Failure {
                end: TransactionEnd::BranchMoved,
                status: precondition(
                    ErrorReason::BranchMoved,
                    None,
                    "A file the acquisition locks changed on the branch since Open",
                ),
            });
        }
        Ok(())
    }

    /// Announces the locks the entries at `confirmed` took: to the `Lock` hook, where one is
    /// registered, how many the transaction newly granted, those that moved left out; then
    /// `resource_unlocked` for the source branch of those that moved, and `resource_locked` for the
    /// branch, one for the user each is held for: a lock that moved stays the caller's, where the
    /// acquisition may be for another user.
    async fn notify(&self, mut confirmed: Vec<usize>) {
        let owner = &self.transaction.owner;
        let moved: Vec<usize> = match &self.moves {
            Some(_) => confirmed
                .iter()
                .copied()
                .filter(|index| self.moved(*index))
                .collect(),
            None => Vec::new(),
        };
        if let Some(hook) = self.extensions.get::<LockHook>() {
            let granted = confirmed.len() - moved.len();
            hook.granted_on(self.transaction.repository, self.branch, owner, granted);
        }
        if let Some(moves) = &self.moves
            && !moved.is_empty()
        {
            Box::pin(self.notify_left(moves, &moved)).await;
            if *moves.caller != **owner {
                self.notify_locked(&moved, &moves.caller).await;
                confirmed.retain(|index| !self.moved(*index));
            }
        }
        self.notify_locked(&confirmed, owner).await;
    }

    /// Sends `resource_unlocked` for the locks the entries at `moved` moved from the source branch,
    /// at most [`NOTIFIED_LOCKS`] at once, each named as the source branch names its file
    /// ([`notify_unlocked`]). Its caller boxes it, once per stream that moved a lock, so that no
    /// other stream's future holds it.
    async fn notify_left(&self, moves: &Moves, moved: &[usize]) {
        let mut naming = UnlockNaming::new(
            self.shared.immutable_store.clone(),
            self.shared.mutable_store.clone(),
        );
        for part in moved.chunks(NOTIFIED_LOCKS) {
            let mut left: Vec<ReleasedLock> = part
                .iter()
                .map(|index| {
                    let lock = &moves.moving[index];
                    ReleasedLock {
                        repository: self.transaction.repository,
                        branch: moves.from,
                        owner: moves.caller.clone(),
                        transaction: lock.transaction,
                        file: self.entries[*index].file,
                        node_id: lock.node_id,
                        confirmed: true,
                        resolved_revision: lock.resolved_revision,
                    }
                })
                .collect();
            notify_unlocked(&*self.shared.notification, &mut naming, &mut left).await;
        }
    }

    /// Sends `resource_locked` for the entries at `taken`, for the branch and `owner`, each
    /// resource named by its path at the revision its node was resolved against, in parts built as
    /// the paths are read ([`NotificationPart`]): the stream holds at most one notification's
    /// resources beside the path it reads. An entry whose path can't be read is left out.
    async fn notify_locked(&self, taken: &[usize], owner: &str) {
        let mut part = NotificationPart::with_capacity(taken.len());
        for &index in taken {
            let mut resource = match self.paths().path(index).await {
                Ok(path) => assemble_resource_for_path(&path, self.branch),
                Err(status) => {
                    debug!(?status, "Left a lock out of its notification");
                    continue;
                }
            };
            if part.ready(&mut resource) {
                self.send_locked(&part, owner).await;
                part.clear();
            }
            part.push(resource);
        }
        if !part.resources().is_empty() {
            self.send_locked(&part, owner).await;
        }
    }

    /// Sends `resource_locked` for `part`'s resources, for the branch and `owner`.
    async fn send_locked(&self, part: &NotificationPart, owner: &str) {
        self.shared
            .notification
            .resource_locked(
                self.transaction.repository,
                self.branch,
                owner,
                part.resources(),
            )
            .await;
    }

    /// The heap bytes the stream keeps for its entries: the capacities of its per-entry lists and
    /// its transaction's.
    #[cfg(feature = "test-util")]
    fn entry_bytes(&self) -> usize {
        self.entries.capacity() * size_of::<Reservation>()
            + self.decided.0.capacity() * size_of::<u64>()
            + self.observed.capacity() * size_of::<(u32, Option<Hash>)>()
            + self.moves.as_ref().map_or(0, |moves| {
                moves.moving.capacity() * size_of::<(usize, Moving)>()
                    + moves.gone.capacity() * size_of::<usize>()
            })
            + self.transaction.entry_bytes()
    }

    /// Counts the outcome of `result`, and sends it to the client or keeps it for the call.
    async fn send_result(&mut self, result: lock_v1::EntryResult) -> Result<(), Failure> {
        self.tally.result(result.outcome());
        if let Answers::Call(results) = &mut self.answers {
            let newly_granted = result.outcome() == Outcome::Granted && !result.already_held;
            match results.binary_search_by(|held| held.file_id.cmp(&result.file_id)) {
                Ok(at) if newly_granted => drop(results.remove(at)),
                Ok(at) => results[at] = result,
                Err(_) if newly_granted => {}
                Err(at) => results.insert(at, result),
            }
            return Ok(());
        }
        self.send(Response::Result(result)).await
    }

    /// Sends `message`, waiting no longer than the idle timeout for the client to take what the
    /// stream queued before it, and failing with `UNAVAILABLE` where the server shuts down
    /// meanwhile. Fails as cancelled where the client left. Waits only where the response channel
    /// is full.
    async fn send(&mut self, message: Response) -> Result<(), Failure> {
        let Answers::Client(tx) = &self.answers else {
            return Err(Status::cancelled("The response stream ended").into());
        };
        let reserved = match tx.try_reserve() {
            Ok(permit) => Ok(permit),
            Err(TrySendError::Closed(())) => Err(()),
            Err(TrySendError::Full(())) => {
                let deadline = Instant::now() + self.shared.limits.idle_timeout;
                let reserved = tokio::select! {
                    biased;
                    () = self.shared.shutdown.cancelled() => return Err(shut_down()),
                    reserved = tokio::time::timeout_at(deadline, tx.reserve()) => reserved,
                };
                match reserved {
                    Err(_elapsed) => {
                        return Err(Failure {
                            end: TransactionEnd::TimedOut,
                            status: Status::deadline_exceeded(
                                "The client took no result within the idle timeout",
                            ),
                        });
                    }
                    Ok(reserved) => reserved.map_err(|_closed| ()),
                }
            }
        };
        let Ok(permit) = reserved else {
            return Err(Status::cancelled("The client left").into());
        };
        permit.send(Ok(lock_v1::AcquireResponse { msg: Some(message) }));
        self.last_activity = Instant::now();
        Ok(())
    }

    /// Ends the response stream with `status`, in the place the stream kept for it.
    fn send_failure(&mut self, status: Status) {
        if let Some(last) = self.last.take() {
            last.send(Err(status));
        }
    }
}
