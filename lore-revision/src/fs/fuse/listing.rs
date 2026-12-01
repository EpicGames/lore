// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A directory's children, packed as one entry array plus one contiguous name
//! arena: a listing is read on every `readdirplus` and `lookup`, so its shape
//! favors a cheap read over a cheap build. A lookup reads the changes since the
//! build from the directory's chain log ([`Listing::lookup`]); anything else
//! rebuilds a listing its directory changed since.

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use lore_base::lore_spawn;
use lore_base::text::fold_eq;
use lore_base::types::Address;
use lore_error_set::prelude::*;
use smallvec::SmallVec;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use zerocopy::FromBytes;
use zerocopy::Immutable;
use zerocopy::IntoBytes;

use crate::BoxFuture;
use crate::filter::FilterStates;
use crate::fs::created_directory::AheadTasks;
use crate::fs::created_directory::creates_directory;
use crate::fs::fuse::FuseProviderError;
use crate::fs::fuse::filesystem::ListingHook;
use crate::fs::fuse::listing_cache::ListingKey;
use crate::fs::fuse::served::Served;
use crate::fs::fuse::view::child_filter;
use crate::fs::fuse::view::filter_states_from_packed;
use crate::fs::fuse::view::filter_states_to_u8;
use crate::fs::fuse::view::view_line;
use crate::hash::hash_string;
use crate::node::ChainLog;
use crate::node::LogMark;
use crate::node::Newest;
use crate::node::Node;
use crate::node::NodeBlock;
use crate::node::NodeExtFlags;
use crate::node::NodeFileMode;
use crate::node::NodeID;
use crate::node::PatchKind;
use crate::repository::RepositoryContext;
use crate::state::Absent;
use crate::state::State;
use crate::state::StateError;
use crate::state::StateNodeChildrenWithNameIterator;
use crate::state::drop_repeated_nodes;
use crate::util::path::RelativePath;

/// The directory of a listing no State directory backs, which never changes.
pub const NO_DIR: NodeID = NodeID::MAX;

/// Bits packed into [`ListingEntry::flags`].
pub mod entry_flags {
    /// The child is a directory rather than a file.
    pub const IS_DIR: u8 = 1;
    /// The child is excluded by the mounted view (task 32); still listed so a
    /// lookup can answer `ENOENT` for it without a separate filter pass.
    pub const VIEW_EXCLUDED: u8 = 2;
    /// The child's content lives under `write/` (`NodeExtFlags::LocalContent`): the host file
    /// answers its READ, size and times.
    pub const LOCAL: u8 = 4;
    /// The child is a symbolic link under `write/`.
    pub const SYMLINK: u8 = 8;
    /// The child is a link: a directory served with the content of the revision it pins
    /// (ADR-00036), which no write changes.
    pub const LINK: u8 = 16;
    /// The child is a directory the mounted view leaves to what lies below it: READDIR lists it
    /// only where a plain instance creates it ([`Listing::left_out`]), and LOOKUP finds it
    /// either way.
    pub const UNDECIDED: u8 = 32;
}

/// One child of a directory.
///
/// 80 bytes so a directory of any size holds its entries in one contiguous
/// allocation with no per-entry heap type; names live in the listing's
/// separate byte arena, sliced by `name_offset`/`name_len`. Holds the full
/// `Address` (hash plus context), not just the content hash, since
/// `immutable::read_into` and address comparisons both need the context.
#[repr(C)]
#[derive(Debug, Clone, Copy, IntoBytes, FromBytes, Immutable)]
pub struct ListingEntry {
    pub name_hash: u64,
    pub size: u64,
    pub address: Address,
    pub name_offset: u32,
    pub name_len: u16,
    pub mode: u16,
    pub flags: u8,
    pub filter_state: u8,
    /// The line the view slot's verdict was decided at ([`view_line`]).
    pub view_line: u16,
    /// The index in the listing's held blocks of the block holding the child.
    pub block: u32,
}

const _: () = assert!(std::mem::size_of::<ListingEntry>() == 80);

/// One child gathered by [`Listing::build`] before it is sorted and packed:
/// the node id and node read from `State`, its name copied off the
/// `NodeNameLock`, its packed view `filter_state` with the line that decided
/// it, its [`VIEW_FLAGS`], and its position in the walk.
type CollectedChild = (NodeID, Node, SmallVec<[u8; 256]>, (u8, u16), u8, u32);

/// What a row flagged [`entry_flags::UNDECIDED`] answers of whether a plain instance creates its
/// directory.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Row {
    Answered(bool),
    /// No answer is recorded.
    Unanswered,
    /// The directory's address moved since the build, so no answer recorded holds.
    Outdated,
}

/// The rows flagged [`entry_flags::UNDECIDED`] that READDIR leaves out of a listing, as a plain
/// instance doesn't create their directories: those of the bitset, one bit per row, or where it
/// holds none, those whose recorded answer is that a plain instance doesn't create the
/// directory, read from the listing at each row. Two words, as the bitset's length lives in its
/// pointer: a thin pointer would cost a second allocation for each bitset built, on a READDIR that
/// decides a row or finds one answering other than as recorded, or a new dependency.
#[derive(Clone)]
pub struct LeftOut(Option<Arc<[AtomicU64]>>);

impl LeftOut {
    /// The rows the listing's recorded answers leave out.
    const RECORDED: Self = Self(None);

    /// Whether READDIR leaves out the row at `index` of `listing`.
    #[inline]
    pub fn holds(&self, listing: &Listing, index: usize) -> bool {
        match &self.0 {
            None => {
                listing.entries[index].flags & entry_flags::UNDECIDED != 0
                    && listing.recorded(index) == Some(false)
            }
            Some(rows) => rows[index / 64].load(Ordering::Relaxed) & (1 << (index % 64)) != 0,
        }
    }

    /// Whether READDIR reads the rows left out from the listing's recorded answers, allocating
    /// nothing.
    #[cfg(feature = "test-util")]
    pub fn is_recorded(&self) -> bool {
        self.0.is_none()
    }
}

/// Why [`Listing::left_out`] cannot say which rows READDIR leaves out.
#[derive(Debug, PartialEq, Eq)]
pub enum Undecided {
    /// A row lists a directory whose address moved since the build: the listing is to be built
    /// again.
    Outdated,
    /// A row has no answer recorded.
    Unanswered,
}

/// A row's answer bit: the directory is decided.
const ROW_DECIDED: u64 = 1;
/// A row's answer bit: the decided directory is created.
const ROW_CREATED: u64 = 2;
/// A row's answer bits.
const ROW_BITS: u64 = ROW_DECIDED | ROW_CREATED;
/// The rows whose answers one word of [`Listing::answers`] holds.
const ROWS_PER_WORD: usize = 32;

/// The decisions of one listing's rows that run at once ([`Listing::left_out_deciding`]).
#[lore_macro::test_pub]
const DECISIONS_AT_ONCE: usize = 16;

/// The decisions the READDIRs of one provider run at once, across its listings: four READDIRs
/// deciding at full width ([`DECISIONS_AT_ONCE`]). A decision past it waits for one to end before
/// it starts.
#[lore_macro::test_pub]
const PROVIDER_DECISIONS: usize = 4 * DECISIONS_AT_ONCE;

/// A provider's limit on the decisions its READDIRs run at once ([`PROVIDER_DECISIONS`]).
pub fn decision_limit() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(PROVIDER_DECISIONS))
}

/// What the decision of a listing's row answers: the row's index, whether a plain instance
/// creates its directory, `None` where the remote could not answer, and the fetches it left
/// running.
type Decided = (usize, Result<Option<bool>, StateError>, AheadTasks);

/// Whether a plain instance creates the directory `node_id` at `path`, held in `state`, its view
/// states `states`, as the decision of the row at `index`: in a future of its own, which a
/// listing spawns, fetching ahead within `tasks` and holding `turn`, its place under the
/// provider's limit ([`PROVIDER_DECISIONS`]), until it ends. `None` where the remote could not answer for a
/// block the decision reads ([`unreachable`]).
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn decide_row(
    (repository, state): (Arc<RepositoryContext>, Arc<State>),
    (node_id, node): (NodeID, Node),
    path: RelativePath,
    (states, mut tasks): (FilterStates, AheadTasks),
    (index, turn): (usize, OwnedSemaphorePermit),
) -> impl Future<Output = Decided> {
    async move {
        let created = match creates_directory(
            &repository,
            &state,
            (node_id, &node),
            &path,
            states,
            &mut tasks,
        )
        .await
        {
            Ok(created) => Ok(Some(created)),
            Err(error) if unreachable(&repository, &error) => Ok(None),
            Err(error) => Err(error),
        };
        drop(turn);
        (index, created, tasks)
    }
}

/// Whether `error`, from a read through `repository`, says the remote could not answer: the
/// connection to it failed, dropped or timed out, or the instance is offline, where a read the
/// local store cannot answer finds no address.
fn unreachable(repository: &RepositoryContext, error: &StateError) -> bool {
    error.is_no_remote()
        || error.is_not_connected()
        || error.is_disconnected()
        || (error.is_address_not_found() && repository.is_offline())
}

/// The entry flags the mounted view decides.
const VIEW_FLAGS: u8 = entry_flags::VIEW_EXCLUDED | entry_flags::UNDECIDED;

/// A directory's children as its chain held them when its chain log stood at `log_seq`.
///
/// Entries are sorted by `(name_hash, name)`, which is what lets
/// [`Listing::find`] (task 33) binary-search the hash and fold-compare only
/// the run that ties.
pub struct Listing {
    pub entries: Box<[ListingEntry]>,
    pub names: Box<[u8]>,
    pub node_ids: Box<[NodeID]>,
    /// The directory listed.
    pub dir: NodeID,
    /// The State `dir` is read from: 0 for the filesystem State, and otherwise the number of the
    /// linked state a link entered ([`LinkedStates`](crate::fs::linked::LinkedStates)).
    pub source: u32,
    /// The directory's log position when the build began: the patches from it on are the
    /// changes the listing does not hold.
    pub log_seq: u32,
    /// The log's detach count when the build began.
    pub detaches: u32,
    /// The log's respell count when the build began.
    pub respells: u32,
    pub skipped_unrepresentable: u32,
    /// Children the build left out as staged deletes.
    pub skipped_staged: u32,
    /// Children the build left out because their block could not give back their name.
    pub skipped_invalid: u32,
    /// The directory's block, held so a check reads it with no State lock; `None` for a
    /// listing no directory backs.
    dir_block: Option<Arc<NodeBlock>>,
    /// The blocks holding the listed nodes, held so a lookup reads a child's record with no
    /// State lock. Each is shared with the State and with every listing of a directory with
    /// children in it, and stays in memory while one holds it.
    blocks: Box<[Arc<NodeBlock>]>,
    /// Two bits per row of what is recorded of whether a plain instance creates its directory,
    /// for a listing flagging a row [`entry_flags::UNDECIDED`]; empty for any other.
    answers: Box<[AtomicU64]>,
}

/// What [`Listing::lookup`] found for a name.
pub enum Hit {
    /// The listed entry at this index, confirmed live under the listed spelling, with its record
    /// as it stands ([`Listing::current_entry`]).
    Listed(usize, ListingEntry),
    /// A node attached since the build, or a listed node now spelled otherwise, with the block
    /// holding its record.
    Added(NodeID, Arc<NodeBlock>),
    Miss,
    /// The listing cannot answer: its directory has no log, the log no longer holds the
    /// patches since the build, a child was respelled since, the block a patch names left
    /// memory, or a listed child's name cannot be read. It is to be rebuilt.
    Stale,
}

/// What [`Listing::lookup`] read of a listed candidate under its block's read lock.
enum Seen {
    /// The node left the entry's name: discarded, moved or renamed.
    Left,
    /// The node holds the name under the listed spelling, with its record as it stands.
    Listed(ListingEntry),
    /// The node holds the name under another spelling.
    Respelled,
    /// The node's name cannot be read from its block.
    Unreadable,
}

impl std::fmt::Debug for Hit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Listed(index, _) => write!(f, "Listed({index})"),
            Self::Added(node, _) => write!(f, "Added({node})"),
            Self::Miss => f.write_str("Miss"),
            Self::Stale => f.write_str("Stale"),
        }
    }
}

impl Listing {
    /// A listing of the given entries that no State directory backs.
    pub fn from_parts(
        entries: Box<[ListingEntry]>,
        names: Box<[u8]>,
        node_ids: Box<[NodeID]>,
    ) -> Self {
        Self {
            entries,
            names,
            node_ids,
            dir: NO_DIR,
            source: 0,
            log_seq: 0,
            detaches: 0,
            respells: 0,
            skipped_unrepresentable: 0,
            skipped_staged: 0,
            skipped_invalid: 0,
            dir_block: None,
            blocks: Box::new([]),
            answers: Box::new([]),
        }
    }

    /// The listing of directory `dir`, held in `dir_block`, while its chain is empty, as a
    /// directory MKDIR just attached holds it; `None` once a child is attached or the directory
    /// is gone. Installs the directory's log first, so a child attached later is found through
    /// it, as for any listing.
    pub fn empty(dir: NodeID, dir_block: Arc<NodeBlock>) -> Option<Arc<Listing>> {
        let (mark, node) = dir_block.watch_chain(Node::index(dir), None);
        if node.is_discarded() || node.child().is_some() {
            return None;
        }
        Some(Arc::new(Self::holding_nothing((dir, 0), mark, dir_block)))
    }

    /// The listing of `dir`, of the State `source` numbers, held in `dir_block`, holding no
    /// entry, from the log position `mark`.
    fn holding_nothing(
        (dir, source): (NodeID, u32),
        mark: LogMark,
        dir_block: Arc<NodeBlock>,
    ) -> Self {
        Self {
            entries: Box::new([]),
            names: Box::new([]),
            node_ids: Box::new([]),
            dir,
            source,
            log_seq: mark.seq,
            detaches: mark.detaches,
            respells: mark.respells,
            skipped_unrepresentable: 0,
            skipped_staged: 0,
            skipped_invalid: 0,
            dir_block: Some(dir_block),
            blocks: Box::new([]),
            answers: Box::new([]),
        }
    }

    /// The directory listed, in the State it is read from.
    pub fn key(&self) -> ListingKey {
        ListingKey {
            source: self.source,
            node: self.dir,
        }
    }

    /// This listing holding `blocks`, as a build leaves it holding the blocks of its entries.
    #[cfg(feature = "test-util")]
    pub fn holding(mut self, blocks: Vec<Arc<NodeBlock>>) -> Self {
        self.blocks = blocks.into_boxed_slice();
        self
    }

    /// The live child spelled `name` under any case-fold-equivalent spelling: a listed entry
    /// still holding its node, read with its spelling from its record, else what the newest
    /// patch for the name since the build says, from the directory's chain log. A listed hit
    /// reads no log, so no change since the build makes it stale. Takes one block read lock at a
    /// time, no State lock, and allocates nothing.
    pub fn lookup(&self, name: &str) -> Hit {
        let Some(dir_block) = &self.dir_block else {
            return self
                .find(name.as_bytes())
                .map_or(Hit::Miss, |index| Hit::Listed(index, self.entries[index]));
        };
        for index in self.folding_to(name) {
            let listed = &self.entries[index];
            let block = &self.blocks[listed.block as usize];
            let node = self.node_ids[index];
            let seen = block.read_node_and_name(node, |record, held| {
                if !describes(listed, record, self.dir) {
                    return Seen::Left;
                }
                match held {
                    Ok(held) if held.as_bytes() == self.name(index) => {
                        Seen::Listed(refreshed(listed, record))
                    }
                    Ok(_) => Seen::Respelled,
                    Err(_) => Seen::Unreadable,
                }
            });
            match seen {
                // A node that left the name falls through to the log, which logged its leaving.
                Seen::Left => {}
                Seen::Listed(entry) => return self.confirmed(dir_block, index, entry),
                Seen::Respelled => return Hit::Added(node, block.clone()),
                Seen::Unreadable => return Hit::Stale,
            }
        }
        self.patched(dir_block, hash_string(name))
    }

    /// A live listed hit, unless the directory is gone.
    fn confirmed(&self, dir_block: &NodeBlock, index: usize, entry: ListingEntry) -> Hit {
        if dir_block.read().node(Node::index(self.dir)).is_discarded() {
            return Hit::Miss;
        }
        Hit::Listed(index, entry)
    }

    /// What the newest patch for `name_hash` since the build says, read under the directory
    /// block's read lock. The child is not read here: two block locks are never held at once.
    fn patched(&self, dir_block: &NodeBlock, name_hash: u64) -> Hit {
        let reader = dir_block.read();
        let at = Node::index(self.dir);
        if reader.node(at).is_discarded() {
            return Hit::Miss;
        }
        let Some(log) = reader.chain_log(at) else {
            return Hit::Stale;
        };
        if log.respells() != self.respells {
            return Hit::Stale;
        }
        self.newest_patch(log, name_hash).unwrap_or(Hit::Miss)
    }

    /// What the newest patch for `name_hash` in `log` since the build says, `None` where there
    /// is none: stale where the log no longer holds every patch since the build.
    fn newest_patch(&self, log: &ChainLog, name_hash: u64) -> Option<Hit> {
        match log.newest(name_hash, self.log_seq) {
            Newest::Uncovered => Some(Hit::Stale),
            Newest::Nothing => None,
            Newest::Patch(patch) => Some(match patch.kind {
                PatchKind::Detached => Hit::Miss,
                PatchKind::Attached => patch
                    .block
                    .upgrade()
                    .map_or(Hit::Stale, |block| Hit::Added(patch.node, block)),
            }),
        }
    }

    /// [`Self::lookup`] of a name a request is about to attach, with, on a miss, the name's
    /// absence: no child of the directory holds its hash, under any spelling or view state, as of
    /// the log position the absence carries, for the attach to check the patches since under its
    /// write locks. The entries under the hash are read before the log, so a node seen gone and
    /// attached again before the log read left its patch there, and the log is read once. No
    /// absence where the build left a child out or an entry under the hash still holds its node,
    /// as a walk by name would find either. Takes one block read lock at a time and allocates
    /// nothing.
    pub fn lookup_to_attach(
        &self,
        state: &crate::state::State,
        name: &str,
    ) -> (Hit, Option<Absent>) {
        let name_hash = hash_string(name);
        let left_out = self.skipped_unrepresentable != 0
            || self.skipped_staged != 0
            || self.skipped_invalid != 0;
        let dir_block = match &self.dir_block {
            Some(dir_block) if !left_out && !self.holds(name_hash) => dir_block,
            _ => return (self.lookup(name), None),
        };
        // No entry under the hash holds its node, so the log alone answers, as in `lookup`.
        let reader = dir_block.read();
        let at = Node::index(self.dir);
        if reader.node(at).is_discarded() {
            return (Hit::Miss, None);
        }
        let Some(log) = reader.chain_log(at) else {
            return (Hit::Stale, None);
        };
        if log.respells() != self.respells {
            return (Hit::Stale, None);
        }
        match self.newest_patch(log, name_hash) {
            None | Some(Hit::Miss) => {
                let absent = Absent::new(state, log.seq(), dir_block.clone(), self.dir, name_hash);
                (Hit::Miss, Some(absent))
            }
            Some(hit) => (hit, None),
        }
    }

    /// Whether a listed entry under `name_hash`, of any spelling or view state, still holds its
    /// node.
    fn holds(&self, name_hash: u64) -> bool {
        self.hash_run(name_hash)
            .any(|index| self.current_entry(index).is_some())
    }

    /// The indices of the rows whose name hash is `name_hash`, which the rows' order keeps
    /// adjacent.
    fn hash_run(&self, name_hash: u64) -> impl Iterator<Item = usize> + '_ {
        let start = self
            .entries
            .partition_point(|entry| entry.name_hash < name_hash);
        (start..self.entries.len())
            .take_while(move |&index| self.entries[index].name_hash == name_hash)
    }

    /// The entry at `index` with its node's record as it stands: the record, read from the block
    /// the listing holds under that block's read lock alone, answers the address, size, mode,
    /// kind and local content, and the listing the name, view state and block. `None` where the
    /// node left the entry's name: discarded, moved to another directory or renamed. A listing no
    /// directory backs answers its entry. Copies by value and allocates nothing.
    pub fn current_entry(&self, index: usize) -> Option<ListingEntry> {
        let listed = &self.entries[index];
        if self.dir_block.is_none() {
            return Some(*listed);
        }
        let node = self.blocks[listed.block as usize].node(Node::index(self.node_ids[index]));
        describes(listed, &node, self.dir).then(|| refreshed(listed, &node))
    }

    /// The row spelled as `name` under any case-fold-equivalent spelling that the build found
    /// view-excluded, with its entry as its node's record stands, where the node still holds the
    /// name: a node the view hides, which LOOKUP answers absent. `None` for a listing no directory
    /// backs, whose rows no node record confirms. Takes one block read lock per candidate and
    /// allocates nothing.
    pub fn hidden_row(&self, name: &str) -> Option<(usize, ListingEntry)> {
        self.dir_block.as_ref()?;
        self.fold_run(name, true)
            .find_map(|index| Some((index, self.current_entry(index)?)))
    }

    /// Whether the node listed at `index` holds the entry's name, read from its record as it
    /// stands under its block's read lock alone. A listing no directory backs answers true.
    pub fn holds_entry(&self, index: usize) -> bool {
        let listed = &self.entries[index];
        self.dir_block.is_none()
            || describes(
                listed,
                &self.blocks[listed.block as usize].node(Node::index(self.node_ids[index])),
                self.dir,
            )
    }

    /// The blocks this listing holds in memory, each once.
    pub fn held_blocks(&self) -> impl Iterator<Item = &Arc<NodeBlock>> {
        let dir = self.dir_block.as_ref().filter(|dir_block| {
            !self
                .blocks
                .iter()
                .any(|block| Arc::ptr_eq(block, dir_block))
        });
        self.blocks.iter().chain(dir)
    }

    /// Whether the listing is the whole directory: it is live and its log has taken no patch
    /// and no respelling since the build. False for a directory with no log.
    pub fn is_current(&self) -> bool {
        self.log_reads(|log| log.seq() == self.log_seq && log.respells() == self.respells)
    }

    /// Whether every listed row is still a member under its spelling: the directory is live and
    /// its log has taken no detach and no respelling since the build. False for a directory with
    /// no log.
    pub fn rows_current(&self) -> bool {
        self.log_reads(|log| log.detaches() == self.detaches && log.respells() == self.respells)
    }

    /// `check` on the directory's log under its block's read lock, where the directory is live;
    /// true for a listing no directory backs.
    fn log_reads(&self, check: impl FnOnce(&ChainLog) -> bool) -> bool {
        let Some(dir_block) = &self.dir_block else {
            return true;
        };
        let reader = dir_block.read();
        let at = Node::index(self.dir);
        !reader.node(at).is_discarded() && reader.chain_log(at).is_some_and(check)
    }

    /// The name of the child at `index`, sliced from the shared arena.
    pub fn name(&self, index: usize) -> &[u8] {
        let entry = &self.entries[index];
        let start = entry.name_offset as usize;
        let end = start + entry.name_len as usize;
        &self.names[start..end]
    }

    pub fn entry(&self, index: usize) -> &ListingEntry {
        &self.entries[index]
    }

    /// The index of the child spelled `name` under any case-fold-equivalent
    /// spelling, or `None` if there is none (including a name view-excluded
    /// from this mounted view, which answers the same as absent).
    ///
    /// `partition_point` narrows to the run of entries sharing `name`'s
    /// [`hash_string`], then each candidate in that run is compared by
    /// [`fold_eq`].
    pub fn find(&self, name: &[u8]) -> Option<usize> {
        self.folding_to(std::str::from_utf8(name).ok()?).next()
    }

    /// The indices of every child spelled as `name` under any case-fold-equivalent spelling,
    /// skipping view-excluded ones: the run sharing `name`'s folded hash, fold-compared.
    pub fn folding_to<'a>(&'a self, name: &'a str) -> impl Iterator<Item = usize> + 'a {
        self.fold_run(name, false)
    }

    /// The indices of the rows spelled as `name` under any case-fold-equivalent spelling whose
    /// view-excluded bit is `excluded`. Every name in the arena was validated as UTF-8 before it
    /// was stored (`validate_node_name_for_store` takes `&str`), so a failed conversion is a
    /// corrupt arena.
    fn fold_run<'a>(&'a self, name: &'a str, excluded: bool) -> impl Iterator<Item = usize> + 'a {
        self.hash_run(hash_string(name)).filter(move |&index| {
            (self.entries[index].flags & entry_flags::VIEW_EXCLUDED != 0) == excluded
                && std::str::from_utf8(self.name(index))
                    .is_ok_and(|candidate| fold_eq(candidate, name))
        })
    }

    /// The record of the directory listed at `index`, where it still holds the entry's name.
    fn child_record(&self, index: usize) -> Option<(NodeID, Node)> {
        let listed = &self.entries[index];
        let node_id = self.node_ids[index];
        let node = self
            .blocks
            .get(listed.block as usize)?
            .node(Node::index(node_id));
        describes(listed, &node, self.dir).then_some((node_id, node))
    }

    /// What the row at `index`, flagged [`entry_flags::UNDECIDED`], answers of whether a plain
    /// instance creates its directory: from the row where the directory has left the entry's
    /// name, holds a local change or holds nothing, which a plain instance creates where the view
    /// keeps it, else as recorded for it, which holds while the directory keeps the address it was
    /// listed with.
    fn row(&self, index: usize) -> Row {
        let Some((_, node)) = self.child_record(index) else {
            return Row::Answered(true);
        };
        if holds_local(&node) {
            return Row::Answered(true);
        }
        let listed = &self.entries[index];
        if node.child().is_none() {
            let states = filter_states_from_packed(listed.filter_state, listed.view_line);
            return Row::Answered(!states.view.excluded());
        }
        if node.address != listed.address {
            return Row::Outdated;
        }
        self.recorded(index).map_or(Row::Unanswered, Row::Answered)
    }

    /// The answer recorded at the row at `index`, flagged [`entry_flags::UNDECIDED`], of whether
    /// a plain instance creates its directory; `None` where none is.
    #[lore_macro::test_pub]
    fn recorded(&self, index: usize) -> Option<bool> {
        let answer = self.answers[index / ROWS_PER_WORD].load(Ordering::Acquire)
            >> (index % ROWS_PER_WORD * 2);
        (answer & ROW_DECIDED != 0).then_some(answer & ROW_CREATED != 0)
    }

    /// Records at each row flagged [`entry_flags::UNDECIDED`] the answer `earlier`, a listing of
    /// the same directory built before this one, recorded at the row of the same node, address
    /// and view states, in one pass over both listings' order.
    pub fn keep_answers(&self, earlier: &Listing) {
        if self.answers.is_empty() || earlier.answers.is_empty() {
            return;
        }
        let mut from = 0;
        for (index, entry) in self.entries.iter().enumerate() {
            if entry.flags & entry_flags::UNDECIDED == 0 {
                continue;
            }
            from +=
                earlier.entries[from..].partition_point(|held| held.name_hash < entry.name_hash);
            let same = (from..earlier.entries.len())
                .take_while(|&held| earlier.entries[held].name_hash == entry.name_hash)
                .find(|&held| {
                    let held_entry = &earlier.entries[held];
                    earlier.node_ids[held] == self.node_ids[index]
                        && held_entry.flags & entry_flags::UNDECIDED != 0
                        && held_entry.address == entry.address
                        && (held_entry.filter_state, held_entry.view_line)
                            == (entry.filter_state, entry.view_line)
                });
            if let Some(created) = same.and_then(|held| earlier.recorded(held)) {
                self.record(index, created);
            }
        }
    }

    /// The rows flagged [`entry_flags::UNDECIDED`], each with what it answers. A listing flagging
    /// none reads no row.
    fn undecided_rows(&self) -> impl Iterator<Item = (usize, Row)> + '_ {
        let end = if self.answers.is_empty() {
            0
        } else {
            self.entries.len()
        };
        (0..end)
            .filter(|&index| self.entries[index].flags & entry_flags::UNDECIDED != 0)
            .map(|index| (index, self.row(index)))
    }

    /// Whether a row is flagged [`entry_flags::UNDECIDED`].
    pub fn leaves_any_below(&self) -> bool {
        !self.answers.is_empty()
    }

    /// Records at the row at `index` whether a plain instance creates its directory.
    fn record(&self, index: usize, created: bool) {
        let shift = index % ROWS_PER_WORD * 2;
        let answer = (ROW_DECIDED | if created { ROW_CREATED } else { 0 }) << shift;
        let _ = self.answers[index / ROWS_PER_WORD].try_update(
            Ordering::AcqRel,
            Ordering::Acquire,
            |word| Some(word & !(ROW_BITS << shift) | answer),
        );
    }

    /// Forgets the answer recorded at the row of the directory `node_id`, whose name hash is
    /// `name_hash`, answering whether one was.
    pub fn forget(&self, node_id: NodeID, name_hash: u64) -> bool {
        self.row_of(node_id, name_hash)
            .is_some_and(|index| self.forget_row(index))
    }

    /// The row flagged [`entry_flags::UNDECIDED`] of the directory `node_id`, whose name hash is
    /// `name_hash`; `None` for a listing flagging none.
    fn row_of(&self, node_id: NodeID, name_hash: u64) -> Option<usize> {
        if self.answers.is_empty() {
            return None;
        }
        self.hash_run(name_hash).find(|&index| {
            self.node_ids[index] == node_id
                && self.entries[index].flags & entry_flags::UNDECIDED != 0
        })
    }

    /// The answer recorded at the row of the directory `node_id`, whose name hash is `name_hash`,
    /// of whether a plain instance creates it; `None` where no row flagged
    /// [`entry_flags::UNDECIDED`] lists the directory.
    pub fn recorded_of(&self, node_id: NodeID, name_hash: u64) -> Option<Option<bool>> {
        self.row_of(node_id, name_hash)
            .map(|index| self.recorded(index))
    }

    /// Records `created` at the row of the directory `node_id`, whose name hash is `name_hash`,
    /// where the row lists it with `address`, answering whether it did.
    pub fn record_listed(
        &self,
        (node_id, name_hash): (NodeID, u64),
        address: Address,
        created: bool,
    ) -> bool {
        let Some(index) = self
            .row_of(node_id, name_hash)
            .filter(|&index| self.entries[index].address == address)
        else {
            return false;
        };
        self.record(index, created);
        true
    }

    /// Records at each row flagged [`entry_flags::UNDECIDED`] with no answer the answer `carried`
    /// gives for its directory and the address the row lists it with.
    pub fn take_carried(&self, carried: impl Fn(NodeID, Address) -> Option<bool>) {
        for (index, entry) in self.entries.iter().enumerate() {
            if entry.flags & entry_flags::UNDECIDED != 0
                && self.recorded(index).is_none()
                && let Some(created) = carried(self.node_ids[index], entry.address)
            {
                self.record(index, created);
            }
        }
    }

    /// Forgets the answer recorded at the row of the directory `node_id`, whose name hash is
    /// `name_hash`, where it is that a plain instance doesn't create it, answering whether it
    /// was; `None` where a row flagged [`entry_flags::UNDECIDED`] lists the directory with no
    /// answer recorded.
    pub fn forget_hidden(&self, node_id: NodeID, name_hash: u64) -> Option<bool> {
        let Some(index) = self.row_of(node_id, name_hash) else {
            return Some(false);
        };
        match self.recorded(index) {
            Some(false) => Some(self.forget_row(index)),
            Some(true) => Some(false),
            None => None,
        }
    }

    /// Forgets the answer recorded at the row of the directory `node_id`, whose name hash is
    /// `name_hash`, answering whether the listing leaves it to what lies below it.
    pub fn forget_undecided(&self, node_id: NodeID, name_hash: u64) -> bool {
        self.row_of(node_id, name_hash)
            .inspect(|&index| {
                self.forget_row(index);
            })
            .is_some()
    }

    /// Forgets the answer recorded at the row at `index`, answering whether one was.
    fn forget_row(&self, index: usize) -> bool {
        let Some(word) = self.answers.get(index / ROWS_PER_WORD) else {
            return false;
        };
        let shift = index % ROWS_PER_WORD * 2;
        word.fetch_and(!(ROW_BITS << shift), Ordering::AcqRel) >> shift & ROW_DECIDED != 0
    }

    /// The rows READDIR leaves out, from the answers recorded, in one pass over the rows flagged
    /// [`entry_flags::UNDECIDED`]: those the recorded answers leave out where every row answers
    /// as recorded, which allocates nothing. `Err` where a row is outdated, else where one has no
    /// answer.
    #[inline]
    pub fn left_out(&self) -> Result<LeftOut, Undecided> {
        if self.answers.is_empty() {
            return Ok(LeftOut::RECORDED);
        }
        let mut unanswered = false;
        let mut as_recorded = true;
        for (index, row) in self.undecided_rows() {
            match row {
                Row::Outdated => return Err(Undecided::Outdated),
                Row::Unanswered => unanswered = true,
                Row::Answered(created) => {
                    as_recorded &= (self.recorded(index) == Some(false)) == !created;
                }
            }
        }
        if unanswered {
            return Err(Undecided::Unanswered);
        }
        Ok(if as_recorded {
            LeftOut::RECORDED
        } else {
            self.left_out_rows()
        })
    }

    /// The rows READDIR leaves out, one bit per row: [`Self::left_out`] where a row answers other
    /// than as recorded, as a directory holding a local change or nothing does.
    fn left_out_rows(&self) -> LeftOut {
        let mut rows = None;
        for (index, row) in self.undecided_rows() {
            if row == Row::Answered(false) {
                self.leave_out(&mut rows, index);
            }
        }
        self.rows_left_out(rows)
    }

    /// `rows` as the rows left out, all zero where `None`.
    fn rows_left_out(&self, rows: Option<Arc<[AtomicU64]>>) -> LeftOut {
        LeftOut(Some(rows.unwrap_or_else(|| {
            (0..self.entries.len().div_ceil(64))
                .map(|_| AtomicU64::new(0))
                .collect()
        })))
    }

    /// [`Self::left_out`], deciding each row with no answer recorded ([`creates_directory`]) in
    /// tasks of their own, at most [`DECISIONS_AT_ONCE`] at a time, each waiting for its turn under
    /// the provider's limit ([`PROVIDER_DECISIONS`]) before it starts, the listing being of the
    /// directory at `path` in `served`. An answer is recorded only where `unchanged` holds once it
    /// is decided and the directory still has the address it was listed with; the rows left out
    /// follow every answer decided, recorded or not. A row whose decision finds the remote
    /// unreachable ([`unreachable`]) is listed with no answer recorded, and decided again by the
    /// next call, and one whose directory moved to another address since the build is listed with
    /// no answer recorded too; any other failure is the call's, once every decision spawned has
    /// ended. Answers with the rows whether it recorded every answer it decided. Returns once the
    /// fetches ahead the decisions left running have ended too; a call dropped before it returns
    /// aborts its decisions, and the fetches ahead they started run on, within the provider's
    /// limit.
    pub async fn left_out_deciding(
        &self,
        served: &Served,
        path: &RelativePath,
        unchanged: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<(LeftOut, bool), StateError> {
        let mut rows = None;
        let mut decisions = JoinSet::new();
        let mut left = AheadTasks::new(served.listings.fetch_ahead().clone());
        let mut failed = Ok(());
        let mut recorded = true;
        for (index, row) in self.undecided_rows() {
            match row {
                Row::Unanswered => {
                    if decisions.len() == DECISIONS_AT_ONCE {
                        failed = self
                            .take_decision(&mut decisions, &mut rows, (unchanged, &mut left))
                            .await
                            .map(|taken| recorded &= taken);
                        if failed.is_err() {
                            break;
                        }
                    }
                    let turn = match served
                        .listings
                        .decisions()
                        .clone()
                        .acquire_owned()
                        .await
                        .internal("waiting for a turn to decide a listed directory")
                    {
                        Ok(turn) => turn,
                        Err(error) => {
                            failed = Err(StateError::from(error));
                            break;
                        }
                    };
                    self.spawn_decision(&mut decisions, served, path, (index, turn));
                }
                Row::Answered(false) => self.leave_out(&mut rows, index),
                Row::Answered(true) => {}
                Row::Outdated => recorded = false,
            }
        }
        while !decisions.is_empty() {
            let taken = self
                .take_decision(&mut decisions, &mut rows, (unchanged, &mut left))
                .await
                .map(|taken| recorded &= taken);
            failed = failed.and(taken);
        }
        left.finish().await;
        failed.map(|()| (self.rows_left_out(rows), recorded))
    }

    /// Spawns into `decisions` the decision of the directory listed at `index` of this listing
    /// of the directory at `path`, where it still holds the entry's name, holding `turn` until it
    /// ends.
    fn spawn_decision(
        &self,
        decisions: &mut JoinSet<Decided>,
        served: &Served,
        path: &RelativePath,
        (index, turn): (usize, OwnedSemaphorePermit),
    ) {
        let (Some(child), Ok(name)) = (
            self.child_record(index),
            std::str::from_utf8(self.name(index)),
        ) else {
            return;
        };
        let entry = &self.entries[index];
        lore_spawn!(
            decisions,
            decide_row(
                (served.repository.clone(), served.state.clone()),
                child,
                path.join(name),
                (
                    filter_states_from_packed(entry.filter_state, entry.view_line),
                    AheadTasks::new(served.listings.fetch_ahead().clone()),
                ),
                (index, turn),
            )
        );
    }

    /// Takes the next decision done from `decisions`, records it where `unchanged` holds before and
    /// after the record and the directory keeps the address it was listed with, and leaves its row
    /// out of `rows` where a plain instance doesn't create the directory and it holds no local
    /// change, which a write may have made as the decision ran, and keeps in `left` the fetches
    /// ahead it left running, answering whether it recorded the answer. A decision that found the
    /// remote unreachable leaves its row listed, with no answer recorded.
    async fn take_decision(
        &self,
        decisions: &mut JoinSet<Decided>,
        rows: &mut Option<Arc<[AtomicU64]>>,
        (unchanged, left): (&(dyn Fn() -> bool + Send + Sync), &mut AheadTasks),
    ) -> Result<bool, StateError> {
        let Some(done) = decisions.join_next().await else {
            return Ok(true);
        };
        let (index, created, tasks) = done.internal("deciding a listed directory")?;
        left.take(tasks);
        let (index, created) = match (index, created) {
            (_, Ok(None)) => return Ok(false),
            (_, Err(error)) => return Err(error),
            (index, Ok(Some(created))) => (index, created),
        };
        let mut recorded = false;
        if unchanged()
            && self
                .child_record(index)
                .is_some_and(|(_, now)| now.address == self.entries[index].address)
        {
            self.record(index, created);
            recorded = unchanged();
            if !recorded {
                self.forget_row(index);
            }
        }
        if !created
            && !self
                .child_record(index)
                .is_some_and(|(_, now)| holds_local(&now))
        {
            self.leave_out(rows, index);
        }
        Ok(recorded)
    }

    /// Sets the bit of the row at `index` in `rows`, made for this listing's rows where `None`.
    fn leave_out(&self, rows: &mut Option<Arc<[AtomicU64]>>, index: usize) {
        rows.get_or_insert_with(|| {
            (0..self.entries.len().div_ceil(64))
                .map(|_| AtomicU64::new(0))
                .collect()
        })[index / 64]
            .fetch_or(1 << (index % 64), Ordering::Relaxed);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Approximate heap footprint, for the listing cache's byte budget.
    pub fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + std::mem::size_of_val(&*self.entries)
            + std::mem::size_of_val(&*self.names)
            + std::mem::size_of_val(&*self.node_ids)
            + std::mem::size_of_val(&*self.blocks)
            + std::mem::size_of_val(&*self.answers)
    }

    /// The entry of `node`, whose name is `name_len` long, with no view state: the caller
    /// sets it where it needs it.
    pub fn entry_of(node: &Node, name_len: usize) -> ListingEntry {
        pack_entry(node, 0, name_len, (0, 0), 0)
    }

    /// Builds a listing from `parent`'s live children in the filesystem State. A link lists
    /// nothing: what it mounts is listed from the linked state it enters
    /// ([`Self::build_in`]).
    ///
    /// `parent_filter` is the mounted view's state at `parent`, and
    /// `parent_path` its path; both feed [`child_filter`] to decide each
    /// child's own `VIEW_EXCLUDED` bit and packed `filter_state`.
    ///
    /// `NodeNameLock` discipline: everything that reads the lock's borrowed
    /// `&str` (the view-filter match, then the copy into a stack-allocated
    /// buffer) happens before the lock is dropped, and it is dropped before
    /// the iterator's next `.await`, so no two block locks are ever held at
    /// once.
    pub async fn build(
        served: &Served,
        parent: NodeID,
        parent_filter: FilterStates,
        parent_path: &RelativePath,
    ) -> Result<Arc<Listing>, FuseProviderError> {
        Self::build_with(served, parent, parent_filter, parent_path, None).await
    }

    /// [`Self::build`], running `walk_hook`, a test's, once the directory's log mark is read and
    /// before the walk, with no lock held.
    pub async fn build_with(
        served: &Served,
        parent: NodeID,
        parent_filter: FilterStates,
        parent_path: &RelativePath,
        walk_hook: Option<&ListingHook>,
    ) -> Result<Arc<Listing>, FuseProviderError> {
        Self::build_in(
            (&served.state, &served.repository, 0),
            served,
            parent,
            parent_filter,
            parent_path,
            walk_hook,
        )
        .await
    }

    /// [`Self::build_with`] of `parent` in `state`, read through `repository`, the State `source`
    /// numbers ([`Self::source`]): the filesystem State, or the linked state a link entered, whose
    /// directory at `parent_path` the mount serves at that path. Each child is filtered by the view
    /// of `viewed`, what the mount serves, as every path the mount serves is: a linked state's
    /// context holds the view in force when its link was entered. Only a listing of the filesystem
    /// State, under a view that can leave a directory to what lies below it ([`Served::decides`]),
    /// leaves a row to it, as a decision reads that State.
    pub async fn build_in(
        (state, repository, source): (&Arc<State>, &Arc<RepositoryContext>, u32),
        viewed: &Served,
        parent: NodeID,
        parent_filter: FilterStates,
        parent_path: &RelativePath,
        walk_hook: Option<&ListingHook>,
    ) -> Result<Arc<Listing>, FuseProviderError> {
        let mut collected: Vec<CollectedChild> = Vec::new();
        let mut skipped_unrepresentable: u32 = 0;
        let mut skipped_staged: u32 = 0;
        let decides = source == 0 && viewed.decides();
        let dir_block = state
            .block(repository.clone(), NodeBlock::index(parent))
            .await
            .forward_any::<FuseProviderError>("reading the directory")?;
        // The mark is read before the walk, so a patch landing during it is replayed.
        let (mark, link) = {
            let (mark, node) = dir_block.watch_chain(Node::index(parent), None);
            (mark, node.is_link())
        };
        if link {
            return Ok(Arc::new(Self::holding_nothing(
                (parent, source),
                mark,
                dir_block,
            )));
        }
        if let Some(hook) = walk_hook {
            hook(parent).await;
        }

        // Boxed and type-erased: the load holds a children iterator of its own, and inline it
        // would grow the future of every request that can build a listing, in size and in the
        // type depth a caller's `Send` check walks.
        let load: BoxFuture<'_, _> =
            Box::pin(state.load_children_with_nametables(repository.clone(), parent));
        let resident = load
            .await
            .forward_any::<FuseProviderError>("loading directory children")?;
        let mut iter =
            StateNodeChildrenWithNameIterator::new(state.clone(), repository.clone(), parent)
                .await
                .forward_any::<FuseProviderError>("opening directory children")?;

        loop {
            let next = iter
                .next()
                .await
                .forward_any::<FuseProviderError>("reading next directory child")?;
            let Some((node_id, node, name_lock)) = next else {
                break;
            };

            // Staged-delete children are defensively excluded: a commit or
            // scan that has not yet swept them should not surface them.
            if node.is_staged_delete() {
                skipped_staged += 1;
                continue; // drops name_lock before the loop's next .await
            }
            // The view match reads the lock's &str directly: it is a pure,
            // synchronous glob match, never an await point or a State call,
            // so doing it before the copy-and-drop below holds no lock across
            // anything it should not.
            let child_path = parent_path.join(&*name_lock);
            let (child_state, view_excluded) = child_filter(
                &viewed.repository,
                parent_filter,
                &child_path,
                !node.is_file(),
            );
            // A local change stays listed outside the view, as an ordinary working tree keeps a
            // local file a view leaves out: a sync narrowing the view past one refuses unless it
            // forwards local changes, which keeps it.
            let view_flags = if view_excluded && !holds_local(&node) {
                entry_flags::VIEW_EXCLUDED
            } else if decides
                && node.is_directory()
                && left_below(
                    &viewed.repository,
                    (parent_filter, child_state),
                    &child_path,
                    (node.child().is_none(), !view_excluded),
                )
            {
                entry_flags::UNDECIDED
            } else {
                0
            };
            let packed_filter_state = (filter_states_to_u8(child_state), view_line(child_state));

            let name: SmallVec<[u8; 256]> = SmallVec::from_slice(name_lock.as_bytes());
            drop(name_lock);

            if !is_representable(&name) {
                skipped_unrepresentable += 1;
                continue;
            }
            let walk_index = collected.len() as u32;
            collected.push((
                node_id,
                node,
                name,
                packed_filter_state,
                view_flags,
                walk_index,
            ));
        }
        let skipped_invalid = iter.skipped_invalid();
        if iter.may_repeat() {
            drop_repeated_nodes(&mut collected, |child| (child.0, child.5));
        }

        collected.sort_by(|a, b| {
            a.1.name_hash
                .cmp(&b.1.name_hash)
                .then_with(|| a.2.cmp(&b.2))
        });

        let mut block_indices: Vec<usize> = collected
            .iter()
            .map(|child| NodeBlock::index(child.0))
            .collect();
        block_indices.sort_unstable();
        block_indices.dedup();
        let mut blocks = Vec::with_capacity(block_indices.len());
        for &index in &block_indices {
            blocks.push(
                state
                    .block(repository.clone(), index)
                    .await
                    .forward_any::<FuseProviderError>("reading a directory child")?,
            );
        }
        // The blocks of children left out stay held too: a walk by name reads them.
        for block in resident {
            if !blocks.iter().any(|held| Arc::ptr_eq(held, &block)) {
                blocks.push(block);
            }
        }

        let mut entries = Vec::with_capacity(collected.len());
        let mut node_ids = Vec::with_capacity(collected.len());
        let mut names: Vec<u8> = Vec::with_capacity(collected.iter().map(|c| c.2.len()).sum());
        let mut undecided = false;

        for (node_id, node, name, packed_filter_state, view_flags, _) in &collected {
            undecided |= view_flags & entry_flags::UNDECIDED != 0;
            let name_offset = names.len();
            names.extend_from_slice(name);
            let mut entry = pack_entry(
                node,
                name_offset,
                name.len(),
                *packed_filter_state,
                *view_flags,
            );
            entry.block = block_indices
                .binary_search(&NodeBlock::index(*node_id))
                .unwrap_or_default() as u32;
            entries.push(entry);
            node_ids.push(*node_id);
        }
        let answers = if undecided {
            (0..collected.len().div_ceil(ROWS_PER_WORD))
                .map(|_| AtomicU64::new(0))
                .collect()
        } else {
            Box::new([]) as Box<[AtomicU64]>
        };

        let listing = Listing {
            entries: entries.into_boxed_slice(),
            names: names.into_boxed_slice(),
            node_ids: node_ids.into_boxed_slice(),
            dir: parent,
            source,
            log_seq: mark.seq,
            detaches: mark.detaches,
            respells: mark.respells,
            skipped_unrepresentable,
            skipped_staged,
            skipped_invalid,
            dir_block: Some(dir_block),
            blocks: blocks.into_boxed_slice(),
            answers,
        };
        if undecided {
            listing.record_empty(collected.iter().map(|child| (&child.1, child.4)));
        }
        Ok(Arc::new(listing))
    }

    /// Records that a plain instance doesn't create the directory of each row flagged
    /// [`entry_flags::UNDECIDED`] that holds nothing and no local change, `rows` giving each
    /// row's record and flags in the listing's order: a directory the view excludes, created only
    /// as the parent of what lies below it.
    fn record_empty<'a>(&self, rows: impl Iterator<Item = (&'a Node, u8)>) {
        for (index, (node, flags)) in rows.enumerate() {
            if flags & entry_flags::UNDECIDED != 0 && node.child().is_none() && !holds_local(node) {
                self.record(index, false);
            }
        }
    }
}

/// The entry of `node`, its name at `name_offset` in the arena and `name_len` long, its view
/// verdict packed with the line that decided it, and the flags of [`VIEW_FLAGS`] in
/// `view_flags`.
fn pack_entry(
    node: &Node,
    name_offset: usize,
    name_len: usize,
    (filter_state, view_line): (u8, u16),
    view_flags: u8,
) -> ListingEntry {
    let mut flags = view_flags & VIEW_FLAGS;
    if node.is_directory() {
        flags |= entry_flags::IS_DIR;
    } else if node.is_link() {
        flags |= entry_flags::IS_DIR | entry_flags::LINK;
    }
    if is_local(node) {
        flags |= entry_flags::LOCAL;
    }
    if node.mode & NodeFileMode::SYMBOLIC_LINK != 0
        || (is_local(node) && node.ext_flags().contains(NodeExtFlags::Symlink))
    {
        flags |= entry_flags::SYMLINK;
    }
    ListingEntry {
        name_hash: node.name_hash,
        size: node.size,
        address: node.address,
        name_offset: name_offset as u32,
        name_len: name_len as u16,
        mode: node.mode,
        flags,
        filter_state,
        view_line,
        block: 0,
    }
}

/// Whether `node` is still the child `entry` lists: live, in `dir`, under the entry's name hash.
fn describes(entry: &ListingEntry, node: &Node, dir: NodeID) -> bool {
    !node.is_discarded() && node.parent == dir && node.name_hash == entry.name_hash
}

/// `listed` with the fields its node's record decides taken from `node`.
fn refreshed(listed: &ListingEntry, node: &Node) -> ListingEntry {
    let mut entry = Listing::entry_of(node, listed.name_len as usize);
    entry.name_offset = listed.name_offset;
    entry.flags |= listed.flags & VIEW_FLAGS;
    entry.filter_state = listed.filter_state;
    entry.view_line = listed.view_line;
    entry.block = listed.block;
    entry
}

/// Whether only what lies below the directory at `path`, with view states `states` and its
/// parent's `parent`, decides whether a plain instance creates it, where the repository holds it
/// `empty` and the walk enters it as `enters` says. A directory the view excludes is left so
/// wherever the walk enters it, empty or not: the build records an empty one as not created
/// ([`Listing::record_empty`]).
fn left_below(
    repository: &RepositoryContext,
    (parent, states): (FilterStates, FilterStates),
    path: &RelativePath,
    (empty, enters): (bool, bool),
) -> bool {
    if states.view.excluded() {
        return enters;
    }
    repository
        .filter
        .view_creates_child_directory(parent, states, path, empty, enters)
        .is_none()
}

/// Whether `node`'s content lives under `write/`.
fn is_local(node: &Node) -> bool {
    node.ext_flags().contains(NodeExtFlags::LocalContent)
}

/// Whether `node` is local content, or a directory holding a local change, which marks each
/// directory above it dirty: what a view leaves listed outside it.
pub(crate) fn holds_local(node: &Node) -> bool {
    is_local(node) || (node.is_directory() && node.is_dirty() && !node.is_dirty_delete())
}

/// Whether `name` can be represented as a directory entry: no `/` or NUL
/// (both reserved by the path syntax a lookup parses), not exactly `.` or
/// `..` (the synthetic self/parent entries `readdirplus` emits itself), and
/// no more than 255 bytes (`NAME_MAX` on the filesystems FUSE mounts onto).
///
/// A `State` never yields the first four: it refuses a name with `/` or NUL,
/// and `.` and `..`, on both the write and the read path. It does hold a name
/// of up to `MAX_NODE_NAME_LEN` bytes, so the length bound is the case this
/// function's skip path sees in practice, such as a non-ASCII name a Windows
/// client committed. The full predicate stays as the definition of an entry
/// FUSE can carry.
pub fn is_representable(name: &[u8]) -> bool {
    if name.is_empty() || name.len() > 255 {
        return false;
    }
    if name == b"." || name == b".." {
        return false;
    }
    !name.iter().any(|&b| b == b'/' || b == 0)
}
