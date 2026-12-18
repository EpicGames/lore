// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A bytes-bounded cache of built [`Listing`]s keyed by the directory's node id in the State it is
//! read from ([`ListingKey`]), which a directory keeps for the life of that State.
//!
//! A hit takes one map shard's read lock and marks the entry referenced, writing only a clear
//! bit. Eviction is the provider's shared CLOCK (`clock.rs`). Two budgets bound the cache apart:
//! the listings' own bytes, and the node blocks cached listings hold in memory, each counted
//! once: the first listing to hold a block charges it and the last to leave gives the charge
//! back. The caches one provider creates share the block charge, since a listing of one may pin
//! a block a listing of another releases.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use lore_base::types::Address;
use tokio::sync::Semaphore;

use crate::fs::created_directory::fetch_ahead_limit;
use crate::fs::fuse::clock;
use crate::fs::fuse::clock::Clock;
use crate::fs::fuse::listing::Listing;
use crate::fs::fuse::listing::decision_limit;
use crate::node::NodeID;

/// Default budget for the listings' own bytes: generous enough that a large tree's directories
/// stay resident, bounded so a pathological one cannot grow the cache without limit.
pub const LISTING_CACHE_BYTES: usize = 256 << 20;

/// Default budget for the node blocks cached listings hold, each counted once. A build's working
/// set is a few hundred megabytes of blocks (326 MB for a `ShaderCompileWorker` cold build); under
/// the listings' own budget they evicted listings the build walked again.
pub const LISTING_BLOCK_BYTES: usize = 1 << 30;

/// A directory a listing lists: node `node` of the State numbered `source`, 0 for the filesystem
/// State and otherwise the linked state a link entered under that number
/// ([`LinkedStates`](crate::fs::linked::LinkedStates)). A node id alone keys a directory of the
/// filesystem State.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ListingKey {
    pub source: u32,
    pub node: NodeID,
}

impl From<NodeID> for ListingKey {
    fn from(node: NodeID) -> Self {
        Self { source: 0, node }
    }
}

#[lore_macro::test_pub]
struct Slot {
    listing: Arc<Listing>,
    referenced: AtomicBool,
}

/// Directory-keyed cache of built directory listings, bounded to `max_bytes` of the listings' own
/// bytes ([`Listing::bytes`]) and `max_pinned` of the node blocks they hold.
#[lore_macro::test_pub]
pub struct ListingCache {
    slots: DashMap<ListingKey, Slot>,
    clock: Clock<ListingKey>,
    bytes: AtomicUsize,
    /// Bytes of the node blocks the listings of this cache and those it shares the charge with
    /// hold, each counted once.
    pinned: Arc<AtomicUsize>,
    max_bytes: usize,
    max_pinned: usize,
    /// By directory node, the answer a sync settled of whether a plain instance creates it, with
    /// the address it holds against, for the listing of its parent built next, until the next sync
    /// that settles answers. A node key holds because a served State frees no published slot but by
    /// a sweep (the State node contract's Slots and Sweeps), so a sweep of the served State drops
    /// these too.
    carried: DashMap<NodeID, (Address, bool)>,
    /// How many answers `carried` holds, read where a listing is built: the map's own count
    /// takes the lock of every shard.
    carrying: AtomicUsize,
    /// The limit on the fetch-ahead tasks the decisions of this cache's listings run at once, one
    /// per provider, as a provider makes one cache and empties it at a view change.
    fetch_ahead: Arc<Semaphore>,
    /// The limit on the decisions this cache's listings run at once, one per provider as
    /// `fetch_ahead` is ([`decision_limit`]).
    decisions: Arc<Semaphore>,
}

impl ListingCache {
    pub fn new(max_bytes: usize, max_pinned: usize) -> Self {
        Self::sharing(
            (max_bytes, max_pinned),
            Arc::new(AtomicUsize::new(0)),
            (fetch_ahead_limit(), decision_limit()),
        )
    }

    /// An empty cache with the budgets `(max_bytes, max_pinned)`, charging its pinned blocks to
    /// `pinned` and running its fetch-ahead tasks within `fetch_ahead` and its decisions within
    /// `decisions`.
    fn sharing(
        (max_bytes, max_pinned): (usize, usize),
        pinned: Arc<AtomicUsize>,
        (fetch_ahead, decisions): (Arc<Semaphore>, Arc<Semaphore>),
    ) -> Self {
        Self {
            slots: DashMap::new(),
            clock: Clock::default(),
            bytes: AtomicUsize::new(0),
            pinned,
            max_bytes,
            max_pinned,
            carried: DashMap::new(),
            carrying: AtomicUsize::new(0),
            fetch_ahead,
            decisions,
        }
    }

    /// The limit on the fetch-ahead tasks the decisions of this cache's listings run at once.
    pub fn fetch_ahead(&self) -> &Arc<Semaphore> {
        &self.fetch_ahead
    }

    /// The limit on the decisions this cache's listings run at once.
    pub fn decisions(&self) -> &Arc<Semaphore> {
        &self.decisions
    }

    /// An empty cache with this one's budgets, sharing its pinned-block charge.
    pub fn fresh(&self) -> Self {
        Self::sharing(
            (self.max_bytes, self.max_pinned),
            self.pinned.clone(),
            (self.fetch_ahead.clone(), self.decisions.clone()),
        )
    }

    /// The listing cached for directory `node`, if any. A hit marks the entry referenced; never
    /// allocates.
    pub fn get(&self, node: impl Into<ListingKey>) -> Option<Arc<Listing>> {
        let slot = self.slots.get(&node.into())?;
        clock::mark(&slot.referenced);
        Some(slot.listing.clone())
    }

    /// Caches `listing` under directory `node`, then evicts until the cache is back within its
    /// budgets.
    pub fn insert(&self, node: impl Into<ListingKey>, listing: Arc<Listing>) {
        self.insert_if(node, listing, || true);
    }

    /// [`Self::insert`] where `admit` agrees, asked under the shard lock the insertion holds, so
    /// no reader sees a listing it refuses. False where it refused.
    pub fn insert_if(
        &self,
        node: impl Into<ListingKey>,
        listing: Arc<Listing>,
        admit: impl FnOnce() -> bool,
    ) -> bool {
        let node = node.into();
        // Charged before the shard lock, which then covers only the decision and the insert.
        self.admit(&listing);
        let slot = Slot {
            listing,
            referenced: AtomicBool::new(false),
        };
        #[allow(clippy::disallowed_methods)]
        let entry = self.slots.entry(node);
        if !admit() {
            drop(entry);
            self.release(&slot.listing);
            return false;
        }
        let replaced = match entry {
            Entry::Occupied(mut occupied) => Some(occupied.insert(slot)),
            Entry::Vacant(vacant) => {
                let _ = vacant.insert(slot);
                None
            }
        };
        match replaced {
            Some(replaced) => self.release(&replaced.listing),
            None => self.clock.push(node),
        }
        self.evict();
        true
    }

    /// The answer the listing cached for directory `parent` records of whether a plain instance
    /// creates its child directory `node`, named by `name_hash`: `Some(None)` where none is known
    /// here, as no listing of `parent` is cached or its row of `node` records none, and `None`
    /// where that listing doesn't leave `node` to what lies below it ([`Listing::recorded_of`]).
    pub fn answer(&self, parent: NodeID, node: NodeID, name_hash: u64) -> Option<Option<bool>> {
        match self.slots.get(&ListingKey::from(parent)) {
            Some(slot) => slot.listing.recorded_of(node, name_hash),
            None => Some(None),
        }
    }

    /// Replaces what the listing cached for directory `parent` records of whether a plain
    /// instance creates its child directory `node`, named by `name_hash`, with `created`, held
    /// while the directory has `address`, or forgets it where `created` is `None`. An answer the
    /// listing cannot hold, as it lists the directory with another address, is carried to the
    /// listing of `parent` built next ([`Self::carry_into`]).
    pub fn settle_answer(
        &self,
        (parent, node, name_hash): (NodeID, NodeID, u64),
        address: Address,
        created: Option<bool>,
    ) {
        let listing = self
            .slots
            .get(&ListingKey::from(parent))
            .map(|slot| slot.listing.clone());
        if let Some(listing) = &listing {
            listing.forget(node, name_hash);
        }
        match created {
            Some(created)
                if listing.is_some_and(|listing| {
                    listing.record_listed((node, name_hash), address, created)
                }) =>
            {
                self.uncarry(node);
            }
            Some(created) => {
                if self.carried.insert(node, (address, created)).is_none() {
                    self.carrying.fetch_add(1, Ordering::Relaxed);
                }
            }
            None => self.uncarry(node),
        }
    }

    /// Drops the answer carried for directory `node`, where one is.
    fn uncarry(&self, node: NodeID) {
        if self.carried.remove(&node).is_some() {
            self.carrying.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// Records into `listing`, built again, the answers a sync settled for its rows that still
    /// list their directory with the address settled with.
    pub fn carry_into(&self, listing: &Listing) {
        if !listing.leaves_any_below() || self.carrying.load(Ordering::Relaxed) == 0 {
            return;
        }
        listing.take_carried(|node, address| {
            let (_, (_, created)) = self
                .carried
                .remove_if(&node, |_, (held, _)| *held == address)?;
            self.carrying.fetch_sub(1, Ordering::Relaxed);
            Some(created)
        });
    }

    /// Forgets what the listing cached for directory `parent` records of its child directory
    /// `node`, named by `name_hash`, where it is that a plain instance doesn't create it,
    /// answering whether it was ([`Listing::forget_hidden`]); `None` where none is known here, as
    /// no listing of `parent` is cached or its row of `node` records none.
    pub fn forget_hidden(&self, parent: NodeID, node: NodeID, name_hash: u64) -> Option<bool> {
        self.slots
            .get(&ListingKey::from(parent))
            .and_then(|slot| slot.listing.forget_hidden(node, name_hash))
    }

    /// Forgets what the listing cached for directory `parent` records of its child directory
    /// `node`, named by `name_hash`, answering whether the listing leaves it to what lies below
    /// it ([`Listing::forget_undecided`]); `None` where no listing of `parent` is cached.
    pub fn forget_undecided(&self, parent: NodeID, node: NodeID, name_hash: u64) -> Option<bool> {
        self.slots
            .get(&ListingKey::from(parent))
            .map(|slot| slot.listing.forget_undecided(node, name_hash))
    }

    /// Drops the listing of directory `node`; its key leaves the clock when the hand reaches it.
    pub fn remove(&self, node: impl Into<ListingKey>) {
        if let Some((_, slot)) = self.slots.remove(&node.into()) {
            self.release(&slot.listing);
        }
    }

    /// Drops the answers carried for the listings built next ([`Self::settle_answer`]).
    pub fn drop_carried(&self) {
        self.carried.clear();
        self.carrying.store(0, Ordering::Relaxed);
    }

    /// Drops every listing.
    pub fn clear(&self) {
        self.drop_carried();
        self.slots.retain(|_, slot| {
            self.release(&slot.listing);
            false
        });
    }

    /// Counts `listing` in the budget: its own bytes and each block it holds that no cached
    /// listing held.
    fn admit(&self, listing: &Listing) {
        self.bytes.fetch_add(listing.bytes(), Ordering::SeqCst);
        for block in listing.held_blocks() {
            if let Some(charge) = block.pin_for_listing() {
                self.pinned.fetch_add(charge, Ordering::SeqCst);
            }
        }
    }

    /// Takes `listing` out of the budget, giving back each block no other cached listing holds.
    fn release(&self, listing: &Listing) {
        self.bytes.fetch_sub(listing.bytes(), Ordering::SeqCst);
        for block in listing.held_blocks() {
            if let Some(charge) = block.unpin_for_listing() {
                self.pinned.fetch_sub(charge, Ordering::SeqCst);
            }
        }
    }

    /// Runs the clock hand while either budget is exceeded.
    #[lore_macro::test_pub]
    fn evict(&self) {
        self.clock.evict(
            || self.over_budget(),
            |key| {
                clock::visit_keyed(
                    &self.slots,
                    key,
                    |slot| &slot.referenced,
                    |slot| self.release(&slot.listing),
                )
            },
        );
    }

    fn over_budget(&self) -> bool {
        self.bytes.load(Ordering::SeqCst) > self.max_bytes
            || self.pinned.load(Ordering::SeqCst) > self.max_pinned
    }

    /// The listings' own bytes.
    pub fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }

    /// The bytes of the node blocks the listings of this cache and those it shares the charge
    /// with hold, each counted once.
    pub fn pinned_bytes(&self) -> usize {
        self.pinned.load(Ordering::Relaxed)
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Drop for ListingCache {
    fn drop(&mut self) {
        self.clear();
    }
}
