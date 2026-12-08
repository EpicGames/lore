// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! What the provider serves: the filesystem State, the context it is read under (and so the view
//! filter), and the listings built from that State, keyed by node id.
//!
//! A sync changes the State in place and republishes the same State, so a reply computed while
//! it ran carries zero cache timeouts ([`Served::superseded`]). The State itself is replaced only
//! by the first publish onto the empty revision a mount starts on, and the listings only by that
//! publish and a view change, which publishes a fresh listing cache and clears the one it
//! replaces.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use arc_swap::ArcSwap;
use lore_base::types::Hash;

use crate::fs::fuse::listing_cache::ListingCache;
use crate::repository::RepositoryContext;
use crate::state::State;

pub struct Served {
    pub state: Arc<State>,
    pub repository: Arc<RepositoryContext>,
    pub listings: Arc<ListingCache>,
    /// Whether the view of `repository` can leave a listed directory to what lies below it
    /// ([`Filter::view_leaves_below`](crate::filter::Filter::view_leaves_below)).
    decides: bool,
    superseded: AtomicBool,
}

impl Served {
    pub fn new(
        state: Arc<State>,
        repository: Arc<RepositoryContext>,
        listings: Arc<ListingCache>,
    ) -> Self {
        Self {
            decides: repository.filter.view_leaves_below(),
            state,
            repository,
            listings,
            superseded: AtomicBool::new(false),
        }
    }

    /// Whether the view served can leave a listed directory to what lies below it, read from the
    /// view's lines once, as this is made.
    pub fn decides(&self) -> bool {
        self.decides
    }

    /// Whether a later publish has replaced this one. A reply computed from a superseded one
    /// carries the shortest cache timeout rather than the usual dentry lifetime.
    pub fn superseded(&self) -> bool {
        self.superseded.load(Ordering::Acquire)
    }

    /// The revision the State stands at.
    pub fn revision(&self) -> Hash {
        self.state.revision()
    }
}

/// The current [`Served`]: `load` is the hot path every request takes once, `publish` the cold
/// path a sync takes once.
pub struct ServedCell {
    current: ArcSwap<Served>,
    /// [`Served::decides`] of what is served, read with no load of it.
    decides: AtomicBool,
}

impl ServedCell {
    pub fn new(first: Arc<Served>) -> Self {
        Self {
            decides: AtomicBool::new(first.decides),
            current: ArcSwap::new(first),
        }
    }

    /// Whether the view served can leave a listed directory to what lies below it, which a
    /// request with nothing to do where none can reads in place of a load.
    pub fn decides(&self) -> bool {
        self.decides.load(Ordering::Acquire)
    }

    /// Lock-free: increments the count of what is served and writes only slots the calling
    /// thread owns. Only a thread's first load may allocate.
    pub fn load(&self) -> Arc<Served> {
        self.current.load_full()
    }

    /// Installs `next`, marks the outgoing one superseded and hands it back. It returns once no
    /// load can still be taking the outgoing one, so the cell holds no reference to it.
    pub fn publish(&self, next: Arc<Served>) -> Arc<Served> {
        self.decides.store(next.decides, Ordering::Release);
        let previous = self.current.swap(next);
        previous.superseded.store(true, Ordering::Release);
        previous
    }
}
