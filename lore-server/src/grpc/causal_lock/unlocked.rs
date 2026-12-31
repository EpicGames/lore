// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The `resource_unlocked` notifications of released locks, whatever released them.

use std::sync::Arc;

use futures::StreamExt;
use futures::stream::FuturesUnordered;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::LockResource;
use lore_revision::branch;
use lore_revision::lock::causal::IN_FLIGHT;
use lore_revision::lock::causal::ReleasedLock;
use lore_revision::lock::util::assemble_resource_for_path;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::node::NodeID;
use lore_revision::notification::NotificationSender;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;
use lore_revision::state::allow_all_repositories;
use tokio::sync::OnceCell;
use tracing::debug;
use tracing::warn;

use super::acquire::NotificationPart;
use super::acquire::file_block;
use super::acquire::state_with_tree;

/// The most states of each kind [`UnlockNaming`] keeps: of holder branches' latest revisions, and
/// of revisions locks were resolved against.
#[lore_macro::test_pub]
const KEPT_STATES: usize = 16;

/// States kept by their revision, at most [`KEPT_STATES`], the oldest replaced first. Allocates
/// its list once, at the first state it keeps.
#[lore_macro::test_pub]
struct KeptStates {
    /// Each kept state by its revision.
    kept: Vec<(Hash, Arc<State>)>,
    /// The place of the oldest once the list is full.
    next: usize,
}

impl KeptStates {
    /// A list that keeps nothing, and has allocated nothing.
    #[lore_macro::test_pub]
    fn new() -> Self {
        Self {
            kept: Vec::new(),
            next: 0,
        }
    }

    /// The state of `revision`, where it is kept.
    fn get(&self, revision: Hash) -> Option<&Arc<State>> {
        self.kept
            .iter()
            .find(|(kept, _)| *kept == revision)
            .map(|(_, state)| state)
    }

    /// Keeps `state`, the state of `revision`, in place of the oldest once [`KEPT_STATES`] are
    /// kept.
    #[lore_macro::test_pub]
    fn keep(&mut self, revision: Hash, state: Arc<State>) {
        if self.kept.len() < KEPT_STATES {
            self.kept.reserve_exact(KEPT_STATES - self.kept.len());
            self.kept.push((revision, state));
        } else {
            self.kept[self.next] = (revision, state);
            self.next = (self.next + 1) % KEPT_STATES;
        }
    }

    fn clear(&mut self) {
        self.kept.clear();
        self.next = 0;
    }
}

/// What [`notify_unlocked`] keeps between the batches of one stream: the view of the repository
/// it named locks of last, the states of the last [`KEPT_STATES`] revisions it found latest on a
/// holder branch and of the last [`KEPT_STATES`] revisions locks were resolved against, each by
/// its revision, and the part it builds each notification in ([`NotificationPart`]), so a stream
/// holds at most one notification's resources beside the path it names. Each such state is read
/// once while it is kept; a failed read keeps nothing, so a later batch reads it again. Allocates
/// each state list once, and grows the part's list to the most resources one notification of the
/// stream names.
#[lore_macro::test_pub]
pub(crate) struct UnlockNaming {
    immutable: Arc<dyn lore_storage::ImmutableStore>,
    mutable: Arc<dyn lore_storage::MutableStore>,
    repository: Option<Arc<RepositoryContext>>,
    latest: KeptStates,
    resolved: KeptStates,
    part: NotificationPart,
}

impl UnlockNaming {
    /// A view over the stores that has read no branch yet.
    #[lore_macro::test_pub]
    pub(crate) fn new(
        immutable: Arc<dyn lore_storage::ImmutableStore>,
        mutable: Arc<dyn lore_storage::MutableStore>,
    ) -> Self {
        Self {
            immutable,
            mutable,
            repository: None,
            latest: KeptStates::new(),
            resolved: KeptStates::new(),
            part: NotificationPart::default(),
        }
    }

    /// The view of `repository`, and the state of `branch`'s latest revision in it, `None` where it
    /// can't be read: reads the branch's latest revision, one mutable store read, then the
    /// revision's state where it isn't kept, keeping it only where the read succeeds. A failed
    /// read, or a latest revision the store no longer holds, is counted in `unread`, logged by no
    /// read itself, since the branch's locks are then named at the revisions they were resolved
    /// against.
    async fn of(
        &mut self,
        repository: RepositoryId,
        branch: BranchId,
        unread: &mut UnreadLatest,
    ) -> (Arc<RepositoryContext>, Option<Arc<State>>) {
        let context = match &self.repository {
            Some(context) if context.id == repository => context.clone(),
            _ => {
                let context = Arc::new(RepositoryContext::new_server_context(
                    self.immutable.clone(),
                    self.mutable.clone(),
                    repository,
                    allow_all_repositories(),
                ));
                self.latest.clear();
                self.resolved.clear();
                self.repository.insert(context).clone()
            }
        };
        let revision = match branch::load_latest(context.clone(), branch).await {
            Ok(latest) if !latest.is_zero() => latest,
            Ok(_) => return (context, None),
            Err(error) => {
                unread.count(repository, branch, &error);
                return (context, None);
            }
        };
        if let Some(state) = self.latest.get(revision) {
            return (context, Some(state.clone()));
        }
        let state = match state_with_tree(&context, revision).await {
            Ok(Some(state)) => Some(state),
            Ok(None) => {
                unread.count(
                    repository,
                    branch,
                    &format_args!("the store no longer holds it"),
                );
                None
            }
            Err(error) => {
                unread.count(repository, branch, &error);
                None
            }
        };
        if let Some(state) = &state {
            self.latest.keep(revision, state.clone());
        }
        (context, state)
    }
}

/// The holder branches whose latest revision one call of [`notify_unlocked`] couldn't read, for
/// one warning at the call's end: how many, and the first one's repository, branch and failure,
/// formatted once.
#[derive(Default)]
struct UnreadLatest {
    branches: u64,
    first: Option<(RepositoryId, BranchId, String)>,
}

impl UnreadLatest {
    /// Counts `branch` of `repository`, whose latest revision failed to read for `reason`.
    fn count(&mut self, repository: RepositoryId, branch: BranchId, reason: &dyn std::fmt::Debug) {
        self.branches += 1;
        if self.first.is_none() {
            self.first = Some((repository, branch, format!("{reason:?}")));
        }
    }

    /// Logs the one warning, where a read failed.
    fn log(&self) {
        if let Some((repository, branch, error)) = &self.first {
            warn!(
                branches = self.branches,
                ?repository,
                ?branch,
                error,
                "Failed to read the latest revision of holder branches to name their released locks"
            );
        }
    }
}

/// Sends `resource_unlocked` for the confirmed locks of `unlocked`, as a release, a force-release
/// or a reap of the stores reports them, or as a confirm moved them: per repository, holder branch
/// and user, in parts built as the paths are read ([`NotificationPart`]), each resource named by
/// [`lock_path`]. A reservation was never announced as locked, so its release isn't announced
/// either. A lock whose path neither revision gives is left out, and the call logs how many were. A
/// holder branch whose latest revision can't be read has its locks named at the revisions they were
/// resolved against, and the call logs one warning with how many such branches there were and the
/// first one's failure: one formatted message per call.
///
/// Sorts `unlocked`, the confirmed locks first, by repository, branch, user and revision, and keeps
/// every lock, so a caller can still answer for each. Reads each holder branch's latest revision
/// once per call through `naming`, one mutable store read, and its state only where `naming`
/// doesn't keep that revision's, names the locks resolved against one revision as
/// [`name_resolved`] does, and builds each notification in the part `naming` keeps, which it
/// empties first. Allocates each named lock's path.
#[lore_macro::test_pub]
pub(crate) async fn notify_unlocked(
    notification: &dyn NotificationSender,
    naming: &mut UnlockNaming,
    unlocked: &mut [ReleasedLock],
) {
    unlocked.sort_unstable_by(|a, b| {
        (
            !a.confirmed,
            a.repository,
            a.branch,
            &a.owner,
            a.resolved_revision,
        )
            .cmp(&(
                !b.confirmed,
                b.repository,
                b.branch,
                &b.owner,
                b.resolved_revision,
            ))
    });
    let confirmed = unlocked.partition_point(|lock| lock.confirmed);
    naming.part.clear();
    let mut unnamed = 0u64;
    let mut unread = UnreadLatest::default();
    for branch_locks in
        unlocked[..confirmed].chunk_by(|a, b| a.repository == b.repository && a.branch == b.branch)
    {
        let holder = &branch_locks[0];
        let (repository, latest) = naming
            .of(holder.repository, holder.branch, &mut unread)
            .await;
        for group in branch_locks.chunk_by(|a, b| a.owner == b.owner) {
            let to = Unlocked {
                notification,
                repository: holder.repository,
                branch: holder.branch,
                owner: &group[0].owner,
            };
            for locks in group.chunk_by(|a, b| a.resolved_revision == b.resolved_revision) {
                unnamed += name_resolved(
                    &mut naming.resolved,
                    &repository,
                    latest.as_ref(),
                    locks,
                    &to,
                    &mut naming.part,
                )
                .await;
            }
            to.send(&mut naming.part).await;
        }
    }
    if unnamed > 0 {
        warn!(
            unnamed,
            "Causal locks that left their branch, whose path no revision gave, were not announced as unlocked"
        );
    }
    unread.log();
}

/// Adds to `part` the resource of each of `locks` whose path [`lock_path`] reads, all locks of one
/// holder branch and user, whose latest revision's state is `latest`, resolved against one
/// revision, sending the part through `to` where a resource must wait for it ([`Unlocked::add`]):
/// reads the paths at most [`IN_FLIGHT`] at once, reading that revision where one of
/// them needs it and `kept` doesn't hold it, and keeping it there where the read succeeds, so
/// that a later batch reads again a revision whose read failed. Returns how many of `locks` it
/// gave no path.
async fn name_resolved(
    kept: &mut KeptStates,
    repository: &Arc<RepositoryContext>,
    latest: Option<&Arc<State>>,
    locks: &[ReleasedLock],
    to: &Unlocked<'_>,
    part: &mut NotificationPart,
) -> u64 {
    let revision = locks[0].resolved_revision;
    let state = kept.get(revision).cloned();
    let read = state.is_none();
    let resolved = OnceCell::new_with(state.map(Some));
    let mut pending = locks.iter();
    let mut in_flight = FuturesUnordered::new();
    let mut unnamed = 0;
    loop {
        while in_flight.len() < IN_FLIGHT
            && let Some(lock) = pending.next()
        {
            in_flight.push(lock_path(repository, lock, latest, &resolved));
        }
        let Some(path) = in_flight.next().await else {
            break;
        };
        match path {
            Some(path) => {
                to.add(part, assemble_resource_for_path(path, locks[0].branch))
                    .await;
            }
            None => unnamed += 1,
        }
    }
    drop(in_flight);
    if read && let Some(Some(state)) = resolved.into_inner() {
        kept.keep(revision, state);
    }
    unnamed
}

/// Where the released locks of one holder branch and user are announced.
struct Unlocked<'a> {
    notification: &'a dyn NotificationSender,
    repository: RepositoryId,
    branch: BranchId,
    owner: &'a str,
}

impl Unlocked<'_> {
    /// Adds `resource` to `part`, first sending the part and emptying it where `resource` must wait
    /// for it ([`NotificationPart::ready`]).
    async fn add(&self, part: &mut NotificationPart, mut resource: LockResource) {
        if part.ready(&mut resource) {
            self.send(part).await;
        }
        part.push(resource);
    }

    /// Sends `resource_unlocked` for `part`'s resources, where it holds any, and empties it.
    async fn send(&self, part: &mut NotificationPart) {
        if part.resources().is_empty() {
            return;
        }
        self.notification
            .resource_unlocked(self.repository, self.branch, self.owner, part.resources())
            .await;
        part.clear();
    }
}

/// The path of `lock`'s file: at its holder branch's latest revision, `latest`, where the node
/// the lock records still holds the file there, and otherwise at the revision the node was
/// resolved against, read into `resolved` the first time a lock of that revision needs it.
/// `None` where neither revision gives a path.
async fn lock_path(
    repository: &Arc<RepositoryContext>,
    lock: &ReleasedLock,
    latest: Option<&Arc<State>>,
    resolved: &OnceCell<Option<Arc<State>>>,
) -> Option<String> {
    if let Some(latest) = latest
        && let Some(path) = file_path(latest, repository, lock.node_id, lock.file).await
    {
        return Some(path);
    }
    resolved
        .get_or_init(|| async {
            State::deserialize(repository.clone(), lock.resolved_revision)
                .await
                .map_err(|error| debug!(?error, "Can't read a released lock's revision"))
                .ok()
        })
        .await
        .as_ref()?
        .node_path(repository.clone(), lock.node_id)
        .await
        .ok()
        .filter(|path| !path.is_empty())
}

/// The path of `node` in `state`, whose tree is read, where the node is a file whose id is
/// `file`. Reads the node's block once: the walk to the root finds it in `state` while this holds
/// it. `None` where the node doesn't hold the file, or the block or a name can't be read.
async fn file_path(
    state: &State,
    repository: &Arc<RepositoryContext>,
    node: NodeID,
    file: Context,
) -> Option<String> {
    let (block, _) = file_block(state, repository, node, file).await.ok()??;
    let path = state.node_path(repository.clone(), node).await.ok();
    drop(block);
    path
}
