// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The revision trees that calls look paths up in, shared between the calls of a server, and the
//! places that bound how many calls read trees at once.

use std::sync::Arc;

use lore_base::cancellation::unless_cancelled;
use lore_base::error::Cancelled;
use lore_base::types::Hash;
use lore_revision::lore::RepositoryId;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::MAX_BLOCK_CACHE;
use lore_revision::state::State;
use parking_lot::Mutex;
use tokio::sync::OnceCell;
use tokio::sync::Semaphore;
use tokio::sync::SemaphorePermit;
use tonic::Status;

use super::acquire::read_state;
use super::acquire::strict_view;
use crate::grpc::check_request_cancelled;

/// The most states a [`KeptStates`] keeps.
#[lore_macro::test_pub]
pub(super) const KEPT_STATES: usize = 16;

/// The most calls that hold a [`TreePlace`] at once.
pub const TREE_PLACES: usize = 16;

/// States kept by a key, such as their revision, at most [`KEPT_STATES`], the one used longest ago
/// replaced first. Allocates its list once, at the first state it keeps.
#[lore_macro::test_pub]
pub(super) struct KeptStates<K, S> {
    /// Each kept state by its key, from the one used longest ago to the one used last.
    kept: Vec<(K, S)>,
}

impl<K: PartialEq, S> KeptStates<K, S> {
    /// A list that keeps nothing, and has allocated nothing.
    #[lore_macro::test_pub]
    pub(super) const fn new() -> Self {
        Self { kept: Vec::new() }
    }

    /// The state of `key`, where it is kept, which is then the one used last.
    #[lore_macro::test_pub]
    pub(super) fn get(&mut self, key: &K) -> Option<&S> {
        let at = self.kept.iter().position(|(kept, _)| kept == key)?;
        self.kept[at..].rotate_left(1);
        self.kept.last().map(|(_, state)| state)
    }

    /// Keeps `state` under `key`, which no kept state has, as the one used last, and answers the
    /// one used longest ago where [`KEPT_STATES`] were kept, whose place it takes.
    #[lore_macro::test_pub]
    pub(super) fn keep(&mut self, key: K, state: S) -> Option<S> {
        let replaced = if self.kept.len() < KEPT_STATES {
            self.kept.reserve_exact(KEPT_STATES - self.kept.len());
            None
        } else {
            Some(self.kept.remove(0).1)
        };
        self.kept.push((key, state));
        replaced
    }

    /// Takes out the states used longest ago until `size` of those left comes to at most `limit`
    /// in all, and answers them.
    fn keep_within(&mut self, limit: usize, size: impl Fn(&S) -> usize) -> Vec<(K, S)> {
        let mut total = 0;
        let fitting = self
            .kept
            .iter()
            .rev()
            .take_while(|(_, state)| {
                total += size(state);
                total <= limit
            })
            .count();
        self.kept.drain(..self.kept.len() - fitting).collect()
    }

    pub(super) fn clear(&mut self) {
        self.kept.clear();
    }
}

/// A tree of [`SharedTrees`], read once by the first call that opens it: a read that fails leaves
/// it to the next call.
type SharedTree = Arc<OnceCell<Arc<State>>>;

/// The trees of the revisions calls look paths up in, each read once while it is kept, however
/// many calls look paths up in it at once. A revision never changes, so any number of calls can
/// share its tree.
///
/// A call takes one of [`TREE_PLACES`] places before it opens its first tree ([`Self::place`]) and
/// opens each through it ([`TreePlace::open`]).
///
/// # Memory
///
/// The trees kept are the last [`KEPT_STATES`] opened, and once a call gives its place back, those
/// of them used last whose blocks come to at most [`MAX_BLOCK_CACHE`], as many as one tree keeps.
/// They take about 620 MB where names have 20 bytes on average, and about 32 GB of revisions made to
/// take it, or more where their blocks have the first format:
///
/// - 5,000 blocks at 51.4 KB each, 257 MB, and 40 bytes for each block of a kept revision.
/// - The names in them, 60 MB at 20 bytes a name and 2.6 GB at 1,000, the longest a node in use can
///   have. A stored block can hold 4 MiB of names whatever its nodes use, 21 GB in all, and one of
///   the first format gets a copy of each of its nodes' names, however long.
/// - Of a revision whose blocks have the first format, the one name table of all its blocks, where a
///   name in a block that was read is longer than 43 bytes: up to 268 MB of names and 419 MB of
///   their index, 11 GB for [`KEPT_STATES`] trees, which the count of blocks doesn't show.
/// - The index by name that a State makes of each wide directory a lookup goes through, up to 117
///   bytes an entry: at most 30 MB a tree, and 300 MB for as many entries as those blocks hold.
///
/// Running calls hold more beside them, each tree until the call drops it:
///
/// - A call holds the path of each file it answers, of at most
///   [`MAX_LIVE_PATH`](lore_revision::state::MAX_LIVE_PATH) bytes, and as it crosses links, up to
///   [`IN_FLIGHT`](lore_revision::lock::causal::IN_FLIGHT) lists of a tree's links, 76 bytes a link.
/// - A call with a place holds a tree for each branch its paths name, each link they cross and each
///   branch those lead to. A tree in which it looks files of a directory of 100,000 up takes 21 MB,
///   so a call whose 100 paths each name another branch of such a directory holds 2.1 GB, and
///   [`TREE_PLACES`] of them 34 GB. A tree a call reads most of takes up to [`MAX_BLOCK_CACHE`]
///   blocks, 257 MB beside their names and the index, and [`TREE_PLACES`] calls that each read one
///   hold 4.1 GB of blocks. A tree of the first state format keeps every block the call reads of it.
/// - A caller that keeps a branch's tree past its place, as one that locks the files it resolved
///   does, holds it until it ends. The limit on such callers bounds these trees: 64 of them, each
///   with one tree of such a directory, hold 1.3 GB. The blocks it reads then stay with a tree that
///   is still kept, past the limit until it ends with [`SharedTrees::keep_within_limits`].
pub struct SharedTrees {
    immutable: Arc<dyn lore_storage::ImmutableStore>,
    mutable: Arc<dyn lore_storage::MutableStore>,
    places: Semaphore,
    kept: Mutex<KeptStates<(RepositoryId, Hash), SharedTree>>,
    /// The most blocks the trees kept hold in all once a call gives its place back.
    max_blocks: usize,
}

impl SharedTrees {
    /// No trees yet, of the repositories in the stores.
    pub fn new(
        immutable: Arc<dyn lore_storage::ImmutableStore>,
        mutable: Arc<dyn lore_storage::MutableStore>,
    ) -> Self {
        Self::with_max_blocks(immutable, mutable, MAX_BLOCK_CACHE)
    }

    /// [`Self::new`], keeping at most `max_blocks` blocks.
    #[lore_macro::test_pub]
    fn with_max_blocks(
        immutable: Arc<dyn lore_storage::ImmutableStore>,
        mutable: Arc<dyn lore_storage::MutableStore>,
        max_blocks: usize,
    ) -> Self {
        Self {
            immutable,
            mutable,
            places: Semaphore::new(TREE_PLACES),
            kept: Mutex::new(KeptStates::new()),
            max_blocks,
        }
    }

    /// The view of `repository` its trees are read through ([`strict_view`]).
    pub(super) fn repository(&self, repository: RepositoryId) -> Arc<RepositoryContext> {
        strict_view(&self.immutable, &self.mutable, repository)
    }

    /// A place among the [`TREE_PLACES`] calls that open trees at once, waited for in the order
    /// asked and no longer than until the request is cancelled, which answers `CANCELLED`.
    ///
    /// A call takes one place, whatever number of trees it opens, and gives it back once it has
    /// looked its paths up. It never asks for a place while it has one: calls that each wait for
    /// another's would wait for good. It may hold a place of another kind meanwhile, as long as no
    /// call with a `TreePlace` waits for one of those.
    pub async fn place(&self) -> Result<TreePlace<'_>, Status> {
        let permit = unless_cancelled(self.places.acquire())
            .await
            .map_err(|_cancelled| Status::cancelled(Cancelled.to_string()))?
            .map_err(|_closed| Status::internal("The places to read trees in are closed"))?;
        Ok(TreePlace {
            trees: self,
            _permit: permit,
        })
    }

    /// Drops the trees used longest ago until those left hold at most the blocks kept, as a call
    /// does that gives its place back. A caller that reads on in a tree after that, which can still
    /// be one of those kept, does the same once it is done with it.
    pub fn keep_within_limits(&self) {
        let dropped = self.kept.lock().keep_within(self.max_blocks, |tree| {
            tree.get().map_or(0, |state| state.kept_block_count())
        });
        drop(dropped);
    }
}

/// A call's place among those that open trees at once ([`SharedTrees::place`]). Once it is dropped,
/// the trees kept are within their limits.
pub struct TreePlace<'a> {
    trees: &'a SharedTrees,
    _permit: SemaphorePermit<'a>,
}

impl TreePlace<'_> {
    /// The trees the place is for.
    pub(super) fn trees(&self) -> &SharedTrees {
        self.trees
    }

    /// The state of `revision` of `repository`, a view [`SharedTrees::repository`] made or one of a
    /// repository linked from it, with its tree read: the one kept, or one read now, which calls
    /// that open the revision meanwhile wait for. The revision state and its tree cost two reads,
    /// and the state one allocation beside its own. Fails as [`read_state`] does, with
    /// `UNAVAILABLE` where the store doesn't hold the revision, and with `CANCELLED` where the
    /// request is cancelled before it reads the revision. The zero revision, which a branch without
    /// one is at, is an empty tree, which nothing keeps.
    pub(super) async fn open(
        &self,
        repository: &Arc<RepositoryContext>,
        revision: Hash,
    ) -> Result<Arc<State>, Status> {
        if revision.is_zero() {
            return Ok(State::new());
        }
        let tree = self.tree((repository.id, revision));
        tree.get_or_try_init(|| async {
            check_request_cancelled()?;
            read_state(repository, revision)
                .await?
                .ok_or_else(|| Status::unavailable("A revision of the repository can't be read"))
        })
        .await
        .cloned()
    }

    /// The tree of the revision `key` names, kept from now on where it wasn't.
    fn tree(&self, key: (RepositoryId, Hash)) -> SharedTree {
        let mut kept = self.trees.kept.lock();
        if let Some(tree) = kept.get(&key) {
            return tree.clone();
        }
        let tree = SharedTree::default();
        let replaced = kept.keep(key, tree.clone());
        drop(kept);
        drop(replaced);
        tree
    }
}

impl Drop for TreePlace<'_> {
    fn drop(&mut self) {
        self.trees.keep_within_limits();
    }
}

#[cfg(feature = "test-util")]
pub mod test_util {
    use super::*;

    impl SharedTrees {
        /// How many trees are kept, and the blocks they hold.
        pub fn kept(&self) -> (usize, usize) {
            let kept = self.kept.lock();
            let blocks = kept
                .kept
                .iter()
                .filter_map(|(_, tree)| tree.get())
                .map(|state| state.kept_block_count());
            (kept.kept.len(), blocks.sum())
        }
    }
}
