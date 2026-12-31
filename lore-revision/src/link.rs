// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::str::FromStr;
use std::sync::Arc;

use bitflags::bitflags;
use dashmap::DashMap;
use futures::StreamExt;
use futures::TryFutureExt;
use lore_base::text::fold_eq;
use lore_base::types::BranchPoint;
use lore_error_set::prelude::*;
use lore_transport::Connection;
use serde::Serialize;

use crate::bitflagsops;
use crate::branch;
use crate::change::NodeChange;
use crate::errors::*;
use crate::event;
use crate::filter::FilterMode;
use crate::fs::filesystem_provider::InstanceWriteOperationImpl;
use crate::fs::filesystem_provider::with_write_operation;
use crate::fs::realize::VerifiedChanges;
use crate::interface::LoreFileAction;
use crate::interface::LoreNodeStagedAction;
use crate::interface::LoreNodeType;
use crate::interface::LoreString;
use crate::lore::Address;
use crate::lore::BranchId;
use crate::lore::Context;
use crate::lore::Hash;
use crate::lore::RepositoryId;
use crate::lore::execution_context;
use crate::lore_debug;
use crate::lore_info;
use crate::lore_trace;
use crate::node::Node;
use crate::node::NodeBlock;
use crate::node::NodeExtFlags;
use crate::node::NodeFlags;
use crate::node::NodeID;
use crate::node::NodeIDExt;
use crate::node::ROOT_NODE;
use crate::repository::RepositoryContext;
use crate::repository::RepositoryWriteToken;
use crate::repository::is_reserved_node_name;
use crate::revision;
use crate::revision::sync;
use crate::revision::sync::SyncOptions;
use crate::revision::sync::SyncVerifyArgs;
use crate::revision::sync::sync_verify_filesystem;
use crate::runtime::CancellationCheck;
use crate::runtime::check_cancelled;
use crate::stage;
use crate::state;
use crate::state::Clear;
use crate::state::Ext;
use crate::state::FoundNode;
use crate::state::LinkPin;
use crate::state::LinkPinAgreement;
use crate::state::LinkReference;
use crate::state::Mark;
use crate::state::NodeMapping;
use crate::state::State;
use crate::state::StateError;
use crate::util::path::RelativePath;
use crate::util::path::RelativePathBuf;
use crate::util::path::covering_paths;
use crate::util::serde::u8_as_bool;

pub mod add;
pub mod info;
pub mod list;
pub mod remove;
pub(crate) mod reset;
pub mod update;

#[error_set]
pub enum LinkError {
    Cancelled,
    NodeNotFound,
    LinkNotFound,
    LinkPinsDiverge,
    NotFound,
    FileNotFound,
    RevisionNotFound,
    BranchNotFound,
    WriteRequired,
    Oversized,
    InvalidPath,
    InvalidNodeHierarchy,
    AddressNotFound,
    PayloadNotFound,
    Disconnected,
    NothingStaged,
    BranchAdvanced,
    Conflict,
    InvalidArguments,
    AlreadyLinked,
    LayerNotFound,
    SlowDown,
    NotAuthorized,
    NotAuthenticated,
    Maintenance,
    NoRemote,
    NotSupported,
    LinkPathNotFound,
    NotALink,
    NotALayer,
    BranchAlreadyExists,
    DeleteCurrent,
    DeleteDefault,
    DeleteProtected,
    Divergent,
    IdenticalMetadata,
    LocalModifications,
    LockNotFound,
    LockNotOwned,
    MaxHistorySearchDepth,
    NotConnected,
    RepositoryAlreadyExists,
    RepositoryNotFound,
    SharedStoreNotFound,
    TokenNotFound,
    MissingIdentity,
}

/// Context information for discovered links during tree traversal
///
/// A link is named by the repository holding it, the node it sits at there, and the
/// repository it mounts. That triple is its identity, so a walk reaching the same link twice
/// registers it once whatever path it arrived by.
#[derive(Debug, Clone)]
pub struct LinkContext {
    /// The repository ID that the link points to
    pub link_repository_id: RepositoryId,
    /// The node ID of the link in the parent repository
    pub link_node_id: NodeID,
    /// The repository ID where the link resides
    pub parent_repository_id: RepositoryId,
    /// The state of the linked repository
    pub link_state: Arc<State>,
}

impl PartialEq for LinkContext {
    fn eq(&self, other: &Self) -> bool {
        self.link_repository_id == other.link_repository_id
            && self.link_node_id == other.link_node_id
            && self.parent_repository_id == other.parent_repository_id
    }
}

impl Eq for LinkContext {}

impl std::hash::Hash for LinkContext {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.link_repository_id.hash(state);
        self.link_node_id.hash(state);
        self.parent_repository_id.hash(state);
    }
}

/// Maps link contexts to whether they need rehashing
/// Uses `DashMap` for concurrent access without additional wrapper
#[derive(Debug, Default)]
pub struct LinkTracker {
    links: DashMap<LinkContext, bool>,
    /// The state the mounts of a repository stage into, by parent and repository.
    states: SharedByPin<(RepositoryId, RepositoryId), Arc<State>>,
}

/// What the mounts of one linked repository share, opened once: one for every mount, and one for
/// each mount pinning a revision that one is not staged on, as mounts written before every mount
/// shared one pin can.
#[derive(Debug)]
pub(crate) struct SharedByPin<K, V>(parking_lot::Mutex<OpenedOnce<K, V>>);

type OpenedOnce<K, V> = HashMap<(K, Option<Hash>), Arc<tokio::sync::OnceCell<V>>>;

impl<K, V> Default for SharedByPin<K, V> {
    fn default() -> Self {
        Self(parking_lot::Mutex::default())
    }
}

impl<K: Copy + Eq + std::hash::Hash, V: Clone> SharedByPin<K, V> {
    fn cell(&self, key: K, own: Option<Hash>) -> Arc<tokio::sync::OnceCell<V>> {
        self.0.lock().entry((key, own)).or_default().clone()
    }

    /// The value of `key` for a mount pinning `pin`: the shared one, opened by `open_shared`, where
    /// `pin` is its revision or the one it is staged on (`staged_on`), else the mount's own, opened
    /// by `open_own`.
    pub(crate) async fn get_or_open<E, Shared, Own>(
        &self,
        (key, pin): (K, Hash),
        staged_on: impl Fn(&V) -> [Hash; 2],
        open_shared: impl FnOnce() -> Shared,
        open_own: impl FnOnce() -> Own,
    ) -> Result<V, E>
    where
        Shared: Future<Output = Result<V, E>>,
        Own: Future<Output = Result<V, E>>,
    {
        let shared = self
            .cell(key, None)
            .get_or_try_init(open_shared)
            .await?
            .clone();
        if staged_on(&shared).contains(&pin) {
            return Ok(shared);
        }
        Ok(self
            .cell(key, Some(pin))
            .get_or_try_init(open_own)
            .await?
            .clone())
    }
}

impl LinkTracker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    #[lore_macro::test_pub]
    fn add_link(&self, link_context: LinkContext) {
        // The guard dies at the `;`, so the shard lock is not held across an await. A link a task
        // tracks again keeps the modification another task marked on it.
        #[allow(clippy::disallowed_methods)]
        self.links.entry(link_context).or_insert(false);
    }

    /// Tracks the link at `link_node` of `parent`, pinning `pin` of `link_repository_id`, and
    /// answers the state it stages into, which every mount of it in `parent` shares
    /// ([`open_shared_linked_state`]), so the tasks of one walk stage into one revision.
    pub async fn track(
        &self,
        (parent_repository, parent_state): (&Arc<RepositoryContext>, &Arc<State>),
        link_node: NodeID,
        link_repository_id: RepositoryId,
        pin: Hash,
    ) -> Result<Arc<State>, StateError> {
        // Boxed, as only a walk crossing a link reaches it, and inline it would grow the future of
        // every directory the walk stages.
        let link_state = Box::pin(self.states.get_or_open(
            ((parent_repository.id, link_repository_id), pin),
            |state| [state.revision(), state.committed_revision()],
            || open_shared_linked_state(parent_repository, parent_state, link_repository_id, pin),
            || async {
                let link_context = parent_repository.to_link_context(link_repository_id).await;
                State::deserialize(link_context, pin).await
            },
        ))
        .await?;
        self.add_link(LinkContext {
            link_repository_id,
            link_node_id: link_node,
            parent_repository_id: parent_repository.id,
            link_state: link_state.clone(),
        });
        Ok(link_state)
    }

    /// Stops tracking the link to `link_repository_id` at `link_node_id` in
    /// `parent_repository_id`, which the unstage dropped.
    pub fn remove_link(
        &self,
        link_repository_id: RepositoryId,
        link_node_id: NodeID,
        parent_repository_id: RepositoryId,
    ) {
        self.links.retain(|link, _| {
            (
                link.link_repository_id,
                link.link_node_id,
                link.parent_repository_id,
            ) != (link_repository_id, link_node_id, parent_repository_id)
        });
    }

    /// Marks the links into `repository` as needing rehashing.
    ///
    /// A link's target is always a repository reached through a link, so for any other
    /// repository this returns before iterating the map, which allocates for every shard.
    pub fn on_node_changed(&self, repository: &RepositoryContext) {
        if !repository.is_link() {
            return;
        }
        for mut entry in self.links.iter_mut() {
            if entry.key().link_repository_id == repository.id {
                *entry.value_mut() = true;
            }
        }
    }

    pub fn get_links_needing_rehash(&self) -> Vec<LinkContext> {
        self.links
            .iter()
            .filter_map(|entry| {
                if *entry.value() {
                    Some(entry.key().clone())
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn has_modifications(&self) -> bool {
        self.links.iter().any(|entry| *entry.value())
    }

    /// Marks as needing rehashing each tracked link whose state holds changes not yet serialized,
    /// for a walk that changes the states it tracks without reporting each change.
    pub fn mark_changed_states(&self) {
        for mut entry in self.links.iter_mut() {
            if entry.key().link_state.is_dirty() {
                *entry.value_mut() = true;
            }
        }
    }

    /// All tracked link contexts, regardless of whether they were marked as
    /// modified. Used to resolve parent states when folding a nested change up
    /// through intermediate links that were crossed but not directly modified.
    pub fn all_links(&self) -> Vec<LinkContext> {
        self.links.iter().map(|entry| entry.key().clone()).collect()
    }
}

/// The state of `link_repository_id` that the mounts of it in `parent_state` share, opened for a
/// mount pinning `pin`: the first uncommitted revision a mount pins, as a stage leaves the mounts it
/// changed at an uncommitted revision and the others at the committed pin, else `pin`.
pub(crate) async fn open_shared_linked_state(
    parent_repository: &Arc<RepositoryContext>,
    parent_state: &State,
    link_repository_id: RepositoryId,
    pin: Hash,
) -> Result<Arc<State>, StateError> {
    let link_context = parent_repository.to_link_context(link_repository_id).await;
    let mut pins: Vec<Hash> = parent_state
        .link_list(parent_repository.clone())
        .await?
        .iter()
        .filter(|row| row.repository == link_repository_id)
        .map(|row| row.signature)
        .chain([pin])
        .collect();
    pins.sort_unstable();
    pins.dedup();
    let mut opened = futures::future::try_join_all(
        pins.iter()
            .map(|&pinned| State::deserialize(link_context.clone(), pinned)),
    )
    .await?;
    let shared = opened
        .iter()
        .position(|state| state.revision_number() == 0)
        .or_else(|| pins.iter().position(|&pinned| pinned == pin))
        .unwrap_or_default();
    Ok(opened.swap_remove(shared))
}

/// Data for an event reporting a change to a link.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreLinkChangeEventData {
    /// Path of the link within the parent repository.
    pub link_path: LoreString,
    /// Identifier of the repository the link points to.
    pub link_repository: RepositoryId,
    /// Identifier of the branch the link is pinned to.
    pub branch: BranchId,
    /// Hash of the revision the link is pinned to.
    pub revision: Hash,
    /// Kind of change applied to the link.
    pub action: LoreFileAction,
}

/// A mount at a repository root carries an empty path; report it as `/` so
/// every message and event names a path.
pub(crate) fn display_path(path: &str) -> &str {
    if path.is_empty() { "/" } else { path }
}

fn event_link_path(link_path: &str) -> LoreString {
    LoreString::from(display_path(link_path))
}

impl LoreLinkChangeEventData {
    fn new(
        link_path: &str,
        link_repository: RepositoryId,
        branch: BranchId,
        revision: Hash,
        action: LoreFileAction,
    ) -> Self {
        Self {
            link_path: event_link_path(link_path),
            link_repository,
            branch,
            revision,
            action,
        }
    }
}

/// Data for an event reporting how a link's branch was resolved in the linked
/// repository. A repository can be linked at more than one mount path, so a
/// consumer must key on `link_path` together with `link_repository`.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreLinkBranchCreateEventData {
    /// Path of the link within the parent repository.
    pub link_path: LoreString,
    /// Identifier of the repository the link points to.
    pub link_repository: RepositoryId,
    /// Identifier of the branch in the linked repository.
    pub branch: BranchId,
    /// Hash of the latest revision on that branch.
    pub revision: Hash,
    /// Set when a branch with this identifier was already present and was
    /// reused rather than created.
    #[serde(with = "u8_as_bool")]
    pub reused: u8,
}

bitflags! {
    #[repr(transparent)]
    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    pub struct LinkFlags: u32 {
        /// No flags
        const NoFlags = 0;

        /// Disable auto-follow for branch creation
        const DisableAutoFollow = 0b1;
    }
}
bitflagsops!(LinkFlags, u32);

/// How a link's branch was resolved in the linked repository.
///
/// A repository can be linked at more than one mount path, but the branch has a
/// single identity within it, so one outcome describes every mount that follows
/// the same repository.
pub struct LinkBranchOutcome {
    /// Hash of the latest revision on the resolved branch.
    pub revision: Hash,
    /// Set when a branch with this identifier was already present and was
    /// reused rather than created.
    pub reused: bool,
}

/// The context of a failure to read the linked repository `id`.
pub(crate) fn unreachable(id: RepositoryId) -> String {
    format!("Failed to reach linked repository {id}")
}

/// Whether the linked repository `id` refused the caller earlier in this call.
pub(crate) fn denied(id: RepositoryId) -> bool {
    access(id) == Some(false)
}

fn access(id: RepositoryId) -> Option<bool> {
    crate::runtime::try_execution_context().and_then(|context| context.repository_access(id))
}

fn record_access(id: RepositoryId, granted: bool) {
    if let Some(context) = crate::runtime::try_execution_context() {
        context.record_repository_access(id, granted);
    }
}

/// `read` of the repository `id` linked at `path`, or `None` where the repository refuses the
/// caller, which the rest of the call then skips without reading it again. Any other failure names
/// the link.
pub(crate) async fn skip_denied<T, E: ErrorSet + FfiError, P: std::fmt::Display + ?Sized>(
    (id, path): (RepositoryId, &P),
    read: impl Future<Output = Result<T, E>>,
) -> Result<Option<T>, E> {
    if denied(id) {
        return Ok(None);
    }
    let display = || {
        let path = path.to_string();
        display_path(&path).to_owned()
    };
    match read.await {
        Ok(value) => Ok(Some(value)),
        Err(err) if is_refusal(&err) => {
            lore_debug!("Skipping a link, as its linked repository refuses access");
            record_access(id, false);
            Ok(None)
        }
        Err(err) => {
            Err(err).forward_any_with(|| format!("reading linked repository {id} at {}", display()))
        }
    }
}

pub async fn create_branch(
    repository: Arc<RepositoryContext>,
    remote: Arc<Connection>,
    branch_id: Context,
    branch_name: &str,
    branch_category: &str,
    parent_id: Context,
    parent_latest: Hash,
) -> Result<LinkBranchOutcome, LinkError> {
    lore_debug!(
        "Creating link branch {branch_name} for link id {} at revision {parent_latest}",
        repository.id
    );

    let user_id = execution_context().user_id().await;

    let branch_stack = vec![BranchPoint {
        branch: parent_id,
        revision: parent_latest,
    }];

    let revision = remote
        .revision(repository.id)
        .await
        .forward_with::<LinkError, _>(|| unreachable(repository.id))?;

    // The linked repository already owns this branch ID, so adopt it instead of
    // failing the whole cascade.
    if let Ok(existing) = branch::load_remote(remote.clone(), repository.id, branch_id).await
        && !existing.deleted
    {
        return Ok(LinkBranchOutcome {
            revision: existing.latest,
            reused: true,
        });
    }

    let name_taken = branch::find_name_id(repository.clone(), branch_name)
        .await
        .forward::<LinkError>("looking up the branch name in the linked repository")?
        .is_some();
    let branch_name = if name_taken {
        lore_debug!("Link branch with name {branch_name} already exists, appending branch ID");
        std::borrow::Cow::Owned(format!("{branch_name}-{branch_id}"))
    } else {
        std::borrow::Cow::Borrowed(branch_name)
    };

    // A dry run reports the branch at the revision it would start at, creating nothing on the
    // remote.
    if execution_context().globals().dry_run() {
        return Ok(LinkBranchOutcome {
            revision: parent_latest,
            reused: false,
        });
    }

    let latest = revision
        .branch_create(
            branch_id,
            &branch_name,
            branch_category,
            user_id.as_str(),
            &branch_stack,
            None,
        )
        .await
        .forward_with::<LinkError, _>(|| {
            format!(
                "Failed to create branch in linked repository {}",
                repository.id
            )
        })?
        .latest;
    branch::forget_remote(repository.id, branch_id);

    Ok(LinkBranchOutcome {
        revision: latest,
        reused: false,
    })
}

/// Per-link work run at once. Each pins deserialized revisions of its linked repository, as a
/// history walk does, or holds a connection to it, so it shares the bound measured for those.
#[lore_macro::test_pub]
pub(crate) const MAX_CONCURRENT_LINK_TASKS: usize =
    crate::revision::DEFAULT_HISTORY_WALK_CONCURRENCY;

/// Awaits per-link work [`MAX_CONCURRENT_LINK_TASKS`] at a time, in order. After the first error
/// no more work starts, and the error is returned once the work in flight settles, so none is
/// dropped halfway, as a push would be. A future starts no work until it is polled.
#[lore_macro::test_pub]
pub(crate) async fn try_join_links<T, E>(
    work: Vec<impl Future<Output = Result<T, E>>>,
) -> Result<Vec<T>, E> {
    let mut in_flight = futures::stream::FuturesOrdered::new();
    let mut results = Vec::with_capacity(work.len());
    let mut first_error = None;
    let mut work = work.into_iter();
    loop {
        while first_error.is_none()
            && in_flight.len() < MAX_CONCURRENT_LINK_TASKS
            && let Some(future) = work.next()
        {
            in_flight.push_back(future);
        }
        match in_flight.next().await {
            Some(Ok(result)) => results.push(result),
            Some(Err(error)) => {
                first_error.get_or_insert(error);
            }
            None => break,
        }
    }
    first_error.map_or(Ok(results), Err)
}

/// A following link a merge brings in: one the merged side holds to a repository the side it
/// merges into does not link, at a path where the base of the merge does not link it.
#[lore_macro::test_pub]
#[derive(Clone)]
pub(crate) struct IncomingLink {
    /// The path the merged side holds the link at.
    pub link_path: String,
    /// The merged side's row of the link.
    pub link_reference: LinkReference,
    /// The folder of the linked repository the link exposes.
    pub source: LinkSource,
}

impl IncomingLink {
    fn mount_path(&self) -> RelativePath {
        let Ok(path) = RelativePath::from_str(&self.link_path);
        path
    }
}

/// The following links a merge of `state_source` into `state_target`, from `state_base`, brings
/// in, grouped by linked repository.
#[lore_macro::test_pub]
pub(crate) async fn incoming_following_links(
    repository: &Arc<RepositoryContext>,
    state_target: &Arc<State>,
    state_base: &Arc<State>,
    state_source: &Arc<State>,
) -> Result<Vec<(RepositoryId, Vec<IncomingLink>)>, LinkError> {
    let rows = state_source
        .link_list(repository.clone())
        .await
        .forward::<LinkError>("Failed to list links")?;
    let incoming = try_join_links(
        rows.into_iter()
            .filter(LinkReference::follows_parent)
            .map(async |link_reference| {
                let (link_path, node) = tokio::try_join!(
                    state_source.node_path(repository.clone(), link_reference.local_node),
                    state_source.node(repository.clone(), link_reference.local_node),
                )
                .forward::<LinkError>("Failed resolving link node path")?;
                let (target, base) = tokio::try_join!(
                    link_node_to(
                        state_target,
                        repository,
                        &link_path,
                        link_reference.repository
                    ),
                    link_node_to(
                        state_base,
                        repository,
                        &link_path,
                        link_reference.repository
                    ),
                )?;
                Ok::<_, LinkError>(
                    (target.is_none() && base.is_none()).then_some(IncomingLink {
                        link_path,
                        link_reference,
                        source: LinkSource {
                            revision: node.address.hash,
                            node: node.child,
                        },
                    }),
                )
            })
            .collect(),
    )
    .await?;
    Ok(group_by(incoming.into_iter().flatten(), |link| {
        link.link_reference.repository
    }))
}

/// Awaits per-link work [`MAX_CONCURRENT_LINK_TASKS`] at a time, in order, starting none after the
/// first that fails. The work in flight then finishes, so what it did can be undone, and the
/// results end where the work stopped.
pub(crate) async fn join_links_until_failure<T, E>(
    work: Vec<impl Future<Output = Result<T, E>>>,
) -> Vec<Result<T, E>> {
    let mut in_flight = futures::stream::FuturesOrdered::new();
    let mut results = Vec::with_capacity(work.len());
    let mut work = work.into_iter();
    loop {
        let failed = results.iter().any(Result::is_err);
        if !failed
            && in_flight.len() < MAX_CONCURRENT_LINK_TASKS
            && let Some(future) = work.next()
        {
            in_flight.push_back(future);
            continue;
        }
        let Some(result) = in_flight.next().await else {
            return results;
        };
        results.push(result);
    }
}

/// The repositories `state_target` links at a path a merge of `state_source` into it, from
/// `state_base`, keeps them at, each with the pin `state_target` holds it at: each but those the
/// base links there and the merged side removed.
#[lore_macro::test_pub]
pub(crate) async fn repositories_the_merge_keeps(
    repository: &Arc<RepositoryContext>,
    state_target: &Arc<State>,
    state_base: &Arc<State>,
    state_source: &Arc<State>,
) -> Result<HashMap<RepositoryId, Hash>, LinkError> {
    let rows = state_target
        .link_list(repository.clone())
        .await
        .forward::<LinkError>("Failed to list links")?;
    let kept = try_join_links(
        rows.into_iter()
            .map(async |row| {
                let link_path = state_target
                    .node_path(repository.clone(), row.local_node)
                    .await
                    .forward::<LinkError>("Failed resolving link node path")?;
                let (base, source) = tokio::try_join!(
                    link_node_to(state_base, repository, &link_path, row.repository),
                    link_node_to(state_source, repository, &link_path, row.repository),
                )?;
                Ok::<_, LinkError>(
                    (base.is_none() || source.is_some()).then_some((row.repository, row.signature)),
                )
            })
            .collect(),
    )
    .await?;
    Ok(kept.into_iter().flatten().collect())
}

/// The repositories a merge brings in to `holder`, on `branch`, that hold no branch for their links
/// to land on.
pub(crate) struct MergedLinks<'a> {
    pub holder: &'a Arc<RepositoryContext>,
    pub incoming: &'a [(RepositoryId, Vec<IncomingLink>)],
    pub branch: BranchId,
}

/// Gives each repository of each of `merged` the branch its links land on, and so each repository
/// its revision links at every depth, as `branch create` does, reusing one a repository holds
/// already.
///
/// `link add` and `branch create` make that branch when a link starts following a parent branch,
/// and a merged-in link skips both, so without this its revision has no branch to be pushed to. It
/// branches from where the link followed on `merged_branch`, at the revision the link pins.
pub(crate) async fn create_branches_for_merged_links(
    merged: &[MergedLinks<'_>],
    merged_branch: BranchId,
) -> Result<(), LinkError> {
    let holders = try_join_links(
        merged
            .iter()
            .filter(|merged| !merged.incoming.is_empty())
            .map(async |merged| {
                let metadata = branch::metadata(merged.holder.clone(), merged.branch)
                    .await
                    .forward::<LinkError>("Failed getting branch metadata")?;
                let name = branch::name(&metadata)
                    .forward::<LinkError>("Failed getting branch metadata")?
                    .to_owned();
                let category = branch::category(&metadata).unwrap_or_default().to_owned();
                let first_level = merged
                    .incoming
                    .iter()
                    .flat_map(|(link_id, mounts)| {
                        mounts.iter().map(|mount| LinkReach {
                            repository: *link_id,
                            pin: mount.link_reference.signature,
                            branch: mount.link_reference.resolve_branch(merged_branch),
                            names_branch: !mount.link_reference.is_tracking(),
                            source: mount.source,
                            place: LinkPlace::Mounted(mount.mount_path()),
                            holder: (merged.holder.id, Hash::default()),
                            depth: 1,
                            merged_onto: None,
                            kept: true,
                            leads: true,
                            undone: false,
                        })
                    })
                    .collect();
                let reached = Box::pin(collect_with_context(merged.holder, first_level)).await?;
                Ok::<_, LinkError>((merged.branch, name, category, reached))
            })
            .collect(),
    )
    .await?;

    // Every creation runs to completion, so a failure knows each branch the others made.
    let results = try_join_links(
        holders
            .iter()
            .flat_map(|(branch, name, category, reached)| {
                reached.iter().map(move |linked| {
                    let start = &linked.reaches[0];
                    async move {
                        let created = create_merged_link_branch(
                            linked.context.clone(),
                            *branch,
                            name,
                            category,
                            start.branch,
                            start.pin,
                        )
                        .await;
                        Ok::<_, LinkError>((linked, *branch, created))
                    }
                })
            })
            .collect(),
    )
    .await?;

    let mut failure = None;
    let mut created = Vec::with_capacity(results.len());
    for (linked, branch, result) in results {
        match result {
            Ok((link_remote, outcome)) => created.push((linked, branch, link_remote, outcome)),
            Err(err) => {
                failure.get_or_insert(err);
            }
        }
    }
    if let Some(err) = failure {
        // A branch this merge made would outlive the merge, so it is taken back. A retry
        // recreates it.
        for (linked, branch, link_remote, outcome) in created {
            if outcome.reused {
                continue;
            }
            let link_id = linked.repository;
            if let Err(delete_err) = branch::delete_remote(link_remote, link_id, branch).await {
                crate::lore_warn!(
                    "Failed to remove branch {branch} from linked repository {link_id}: \
                     {delete_err}"
                );
            }
        }
        return Err(err);
    }

    for (linked, branch, _, outcome) in created {
        for mount_path in linked
            .reaches
            .iter()
            .filter_map(|reach| reach.place.mount_path())
        {
            report_branch_outcome(
                mount_path.as_str(),
                linked.repository,
                branch,
                outcome.revision,
                outcome.reused,
            );
        }
    }

    Ok(())
}

/// [`create_branch`] in a linked repository, returning the connection a rollback deletes through.
async fn create_merged_link_branch(
    link: Arc<RepositoryContext>,
    branch: BranchId,
    branch_name: &str,
    branch_category: &str,
    parent_branch: BranchId,
    parent_latest: Hash,
) -> Result<(Arc<Connection>, LinkBranchOutcome), LinkError> {
    let link_remote = link
        .remote()
        .await
        .forward::<LinkError>("Failed to connect to link repository")?;
    let outcome = create_branch(
        link,
        link_remote.clone(),
        branch,
        branch_name,
        branch_category,
        parent_branch,
        parent_latest,
    )
    .await?;
    Ok((link_remote, outcome))
}

pub(crate) fn report_branch_outcome(
    link_path: &str,
    link_repository: RepositoryId,
    branch: BranchId,
    revision: Hash,
    reused: bool,
) {
    event::LoreEvent::LinkBranchCreate(LoreLinkBranchCreateEventData {
        link_path: event_link_path(link_path),
        link_repository,
        branch,
        revision,
        reused: reused as u8,
    })
    .send();
}

/// A linked repository a branch cascade acts on.
pub struct LinkTarget {
    pub repository: RepositoryId,
    pub context: Arc<RepositoryContext>,
}

/// Groups the mounts in `link_list` by linked repository, skipping links that
/// opted out of following the parent's branches.
///
/// A repository can be linked at more than one mount path while the branch has a
/// single identity within it, so a cascade acts once per repository rather than
/// once per mount.
pub fn auto_following_mounts(
    link_list: &[LinkReference],
) -> Vec<(RepositoryId, Vec<LinkReference>)> {
    group_by(
        link_list.iter().copied().filter(|link_reference| {
            let follows = link_reference.auto_follows();
            if !follows {
                lore_debug!(
                    "Auto follow disabled for link {}",
                    link_reference.repository
                );
            }
            follows
        }),
        |link_reference| link_reference.repository,
    )
}

/// Groups `items` by the key `key` gives each, in the order the keys first appear.
pub fn group_by<T, K: PartialEq>(
    items: impl IntoIterator<Item = T>,
    key: impl Fn(&T) -> K,
) -> Vec<(K, Vec<T>)> {
    let mut groups: Vec<(K, Vec<T>)> = Vec::new();
    for item in items {
        let item_key = key(&item);
        match groups
            .iter_mut()
            .find(|(group_key, _items)| *group_key == item_key)
        {
            Some((_group_key, group)) => group.push(item),
            None => groups.push((item_key, vec![item])),
        }
    }
    groups
}

/// For operations that cascade into every linked repository, including the
/// links nested inside them.
///
/// A repository reached through several links is listed once. One that refuses
/// the caller is left out.
pub async fn list_with_context(
    repository: Arc<RepositoryContext>,
) -> Result<Vec<LinkTarget>, LinkError> {
    let (state, parent_branch) = current_or_staged_state(repository.clone()).await?;
    let links = state
        .link_list(repository.clone())
        .await
        .forward::<LinkError>("Failed to list links")?;
    let rows = links
        .into_iter()
        .filter(LinkReference::auto_follows)
        .map(|link| (state.as_ref(), link, true, None));
    let first_level = Box::pin(reach_links(&repository, rows, parent_branch)).await?;
    let reached = Box::pin(collect_with_context(&repository, first_level)).await?;
    Ok(reached
        .into_iter()
        .map(|linked| LinkTarget {
            repository: linked.repository,
            context: linked.context,
        })
        .collect())
}

/// A link that a walk over nested links follows.
#[lore_macro::test_pub]
pub(crate) struct LinkReach {
    pub repository: RepositoryId,
    /// The revision the link pins.
    pub pin: Hash,
    /// The branch the link resolves to.
    pub branch: BranchId,
    /// Whether the link names that branch, rather than being on its parent's.
    pub names_branch: bool,
    /// The folder of the linked repository the link exposes.
    pub source: LinkSource,
    pub place: LinkPlace,
    /// The repository holding the link and the revision of it that does, zero for one not written.
    pub holder: (RepositoryId, Hash),
    /// The number of links from the root of the walk to this one, one for a link the root holds.
    pub depth: usize,
    /// The pin the link held before the merge pending in it ([`pins_before_merges`]).
    pub merged_onto: Option<Hash>,
    /// Whether the next commit keeps the link, or [`LinkWalk::keep_outermost_unled`] took it as kept. A
    /// link the root's staged state replaces with another to the repository isn't kept, and one it
    /// removes counts as kept. A link below another is kept where that one is.
    pub kept: bool,
    /// Whether the link helps choose where a cascade's branch starts: a kept link, or one that
    /// [`LinkWalk::lead`] finds.
    pub leads: bool,
    /// Whether no revision holds the link as it is: [`LinkWalk::follow_bases`] made it from one that
    /// pins uncommitted changes to `pin`.
    pub undone: bool,
}

impl LinkReach {
    /// The link with the changes below it undone, so that it pins `base`, the committed revision
    /// they build on. The next commit keeps the changes, not this link.
    fn undone_to(&self, base: Hash) -> Self {
        Self {
            repository: self.repository,
            pin: base,
            branch: self.branch,
            names_branch: self.names_branch,
            source: self.source,
            place: self.place.clone(),
            holder: self.holder,
            depth: self.depth,
            merged_onto: None,
            kept: false,
            leads: false,
            undone: true,
        }
    }
}

/// A revision of a linked repository that a walk read.
#[lore_macro::test_pub]
pub(crate) struct WalkedPin {
    pub pin: Hash,
    pub number: u64,
    /// The hash of the revision's metadata, which records the branch it was committed on.
    pub metadata: Hash,
    /// The committed revision `pin` is, or, where an uncommitted change below the link left it at a
    /// staged revision, which only the instance holds, the one that revision builds on.
    pub base: Hash,
    /// Whether `pin` merges the diverged history of the link's branch, not committed yet, so that
    /// `base`, the pin the link held before, is its second parent.
    pub reconciles: bool,
    /// The repositories the revision's auto-following links reach, sorted, none where the walk
    /// didn't follow them.
    pub linked: Vec<RepositoryId>,
    /// Whether the walk followed the revision's links: it reads one at the depth limit without them.
    pub followed: bool,
    /// Whether a revision the remote holds links the pin, at any depth ([`LinkWalk::mark_pushed`]),
    /// so that the remote holds it with its history.
    pub pushed: bool,
}

impl WalkedPin {
    /// Whether an auto-following link of the revision reaches `repository`.
    pub(crate) fn links(&self, repository: RepositoryId) -> bool {
        self.linked.binary_search(&repository).is_ok()
    }
}

/// A linked repository a walk over nested links reaches.
#[lore_macro::test_pub]
pub(crate) struct ReachedRepository {
    pub repository: RepositoryId,
    pub context: Arc<RepositoryContext>,
    /// Every link reaching the repository, in the order the walk followed them: the outermost first,
    /// and those that [`LinkWalk::follow_bases`] adds after them.
    pub reaches: Vec<LinkReach>,
    /// Every distinct pin of `reaches`.
    pub pins: Vec<WalkedPin>,
}

impl ReachedRepository {
    /// The committed revision `pin` is or builds on ([`WalkedPin::base`]), `None` for a revision the
    /// walk didn't read.
    pub(crate) fn base_of(&self, pin: Hash) -> Option<Hash> {
        self.pins
            .iter()
            .find(|walked| walked.pin == pin)
            .map(|walked| walked.base)
    }

    /// Whether a link leads.
    pub(crate) fn is_led(&self) -> bool {
        self.reaches.iter().any(|reach| reach.leads)
    }

    /// The pins holding uncommitted changes to `revision`.
    pub(crate) fn changes_to(&self, revision: Hash) -> impl Iterator<Item = &WalkedPin> {
        self.pins
            .iter()
            .filter(move |walked| walked.base == revision && walked.pin != revision)
    }

    /// Whether the uncommitted changes to `revision` replace its link to `linked`: the walk followed
    /// the links of some, and each of those links it still.
    fn replaces_link(&self, revision: Hash, linked: RepositoryId) -> bool {
        let followed = || self.changes_to(revision).filter(|walked| walked.followed);
        followed().next().is_some() && followed().all(|walked| walked.links(linked))
    }
}

/// The node a link exposes, in the revision of the linked repository that numbers it.
#[lore_macro::test_pub]
#[derive(Clone, Copy)]
pub(crate) struct LinkSource {
    pub revision: Hash,
    pub node: NodeID,
}

impl LinkSource {
    /// The path of the folder in the repository of `context`, read from `state` where `state` is
    /// the revision numbering the node.
    async fn path(
        self,
        context: &Arc<RepositoryContext>,
        state: &State,
    ) -> Result<RelativePath, LinkError> {
        if self.node == ROOT_NODE {
            return Ok(RelativePath::new());
        }
        let read;
        let numbering = if state.revision() == self.revision {
            state
        } else {
            read = State::deserialize(context.clone(), self.revision)
                .await
                .forward::<LinkError>("Failed deserializing state")?;
            &read
        };
        link_source_path(context.clone(), numbering, self.node)
            .await
            .forward::<LinkError>("Failed resolving link source path")
    }
}

/// Where a link a walk follows stands.
#[lore_macro::test_pub]
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum LinkPlace {
    /// The path the working tree holds it at, from the root of the walk.
    Mounted(RelativePath),
    /// Its path in `holder`, outside the folder each mount of `holder` exposes. A cascade still
    /// follows it.
    Unmounted {
        holder: RepositoryId,
        path: RelativePath,
    },
}

impl LinkPlace {
    pub(crate) fn mount_path(&self) -> Option<&RelativePath> {
        match self {
            Self::Mounted(path) => Some(path),
            Self::Unmounted { .. } => None,
        }
    }
}

impl std::fmt::Display for LinkPlace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Mounted(path) => f.write_str(display_path(path.as_str())),
            Self::Unmounted { holder, path } => {
                write!(f, "{path} in linked repository {holder}")
            }
        }
    }
}

/// The `rows` the root of a walk on `holder_branch` holds, as reaches. Each row names the state
/// holding it, whether it's kept, and its [`LinkReach::merged_onto`].
#[lore_macro::test_pub]
pub(crate) async fn reach_links<'a>(
    repository: &Arc<RepositoryContext>,
    rows: impl IntoIterator<Item = (&'a State, LinkReference, bool, Option<Hash>)>,
    holder_branch: BranchId,
) -> Result<Vec<LinkReach>, LinkError> {
    futures::future::try_join_all(rows.into_iter().map(|(state, link, kept, merged_onto)| {
        HeldLink::read(repository, state, link).map_ok(move |held| {
            let root = Holder {
                repository: repository.id,
                mount: Some(Mount::root()),
                branch: holder_branch,
                depth: 0,
                kept,
            };
            held.reach(&root, state.revision(), merged_onto)
        })
    }))
    .await
}

/// A link row of a holder's revision, with the path the holder holds it at.
struct HeldLink {
    link: LinkReference,
    path: RelativePath,
    source: LinkSource,
}

/// The pin each link of `state` with a merge pending in it held before that merge, by the link's
/// node, as the state's link merge state records it. A merge of the diverged history of the link's
/// branch was built on that pin and holds it as its second parent.
///
/// Few states have an open merge of links, so the read is boxed.
pub(crate) async fn pins_before_merges(
    repository: &Arc<RepositoryContext>,
    state: &State,
) -> Result<HashMap<NodeID, Hash>, StateError> {
    if state.link_merge_hash().is_zero() {
        return Ok(HashMap::new());
    }
    let merges = Box::pin(state.deserialize_link_merge_state(repository.clone())).await?;
    let mut pins = HashMap::with_capacity(merges.len());
    for merge in merges.iter().filter(|merge| !merge.is_conflict()) {
        pins.entry(merge.local_node).or_insert(merge.base.signature);
    }
    Ok(pins)
}

/// A repository holding links, as a walk reaches it.
struct Holder {
    repository: RepositoryId,
    /// Where the working tree holds it, `None` where no mount does.
    mount: Option<Mount>,
    branch: BranchId,
    /// The number of links from the root of the walk to it.
    depth: usize,
    /// Whether the next commit keeps the link to it.
    kept: bool,
}

impl HeldLink {
    async fn read(
        repository: &Arc<RepositoryContext>,
        state: &State,
        link: LinkReference,
    ) -> Result<Self, LinkError> {
        let (node, path) = tokio::try_join!(
            state.node(repository.clone(), link.local_node),
            state.node_path(repository.clone(), link.local_node),
        )
        .forward::<LinkError>("Failed resolving link node")?;
        let Ok(path) = RelativePath::from_str(&path);
        Ok(Self {
            link,
            path,
            source: LinkSource {
                revision: node.address.hash,
                node: node.child,
            },
        })
    }

    /// The link reached through `holder`, whose `revision` holds it, and which held `merged_onto`
    /// before the merge pending in it.
    fn reach(&self, holder: &Holder, revision: Hash, merged_onto: Option<Hash>) -> LinkReach {
        let place = match holder
            .mount
            .as_ref()
            .and_then(|mount| mount.spell(&self.path))
        {
            Some(path) => LinkPlace::Mounted(path),
            None => LinkPlace::Unmounted {
                holder: holder.repository,
                path: self.path.clone(),
            },
        };
        LinkReach {
            repository: self.link.repository,
            pin: self.link.signature,
            branch: self.link.resolve_branch(holder.branch),
            names_branch: !self.link.is_tracking(),
            source: self.source,
            place,
            holder: (holder.repository, revision),
            depth: holder.depth + 1,
            merged_onto,
            kept: holder.kept,
            leads: holder.kept,
            undone: false,
        }
    }
}

/// A revision of a linked repository a walk read, with its auto-following links, none past the
/// depth limit.
struct PinRead {
    state: Arc<State>,
    held: Vec<HeldLink>,
    /// Whether the revision was read above the depth limit, with its links.
    followed: bool,
    /// What [`pins_before_merges`] answers for `state`.
    merged_onto: HashMap<NodeID, Hash>,
}

/// The repositories the links below `first_level`, the links the root of the walk holds, reach, as
/// [`LinkWalk::follow`] follows them.
#[lore_macro::test_pub]
pub(crate) async fn collect_with_context(
    root: &Arc<RepositoryContext>,
    first_level: Vec<LinkReach>,
) -> Result<Vec<ReachedRepository>, LinkError> {
    let mut walk = LinkWalk::new(root.id);
    let level = walk.add(root, first_level).await;
    walk.follow(level).await?;
    Ok(walk.into_reached())
}

/// Reads `pin` of `linked`, reached at `place`, `depth` links below the root of the walk, or `None`
/// where the repository refuses the caller.
async fn read_pin(
    linked: &ReachedRepository,
    pin: Hash,
    place: &LinkPlace,
    depth: usize,
) -> Result<Option<Arc<PinRead>>, LinkError> {
    let context = &linked.context;
    let Some(state) = skip_denied(
        (linked.repository, place),
        State::deserialize(context.clone(), pin),
    )
    .await
    .forward::<LinkError>("Failed deserializing state")?
    else {
        return Ok(None);
    };
    let followed = depth < crate::state::MAX_LINK_DEPTH;
    let held = if followed {
        let links = state
            .link_list(context.clone())
            .await
            .forward_with::<LinkError, _>(|| unreachable(linked.repository))?;
        futures::future::try_join_all(
            links
                .into_iter()
                .filter(LinkReference::auto_follows)
                .map(|link| HeldLink::read(context, &state, link)),
        )
        .await?
    } else {
        Vec::new()
    };
    let merged_onto = pins_before_merges(context, &state)
        .await
        .forward::<LinkError>("Failed reading link merge state")?;
    Ok(Some(Arc::new(PinRead {
        state,
        held,
        followed,
        merged_onto,
    })))
}

/// The links of `pin` of `linked`, which `read` holds where it was read already, reached through
/// each of `reaches`, the links of one level pinning it, that is above the depth limit, or `None`
/// where the repository refuses the caller. A link no mount of `reaches` holds is reached once,
/// unmounted, and so is one that no mount of the kept ones holds, through a kept one.
async fn follow_pin(
    linked: &ReachedRepository,
    pin: Hash,
    read: Option<Arc<PinRead>>,
    reaches: Vec<&LinkReach>,
) -> Result<Option<(Arc<PinRead>, Vec<LinkReach>)>, LinkError> {
    let context = &linked.context;
    let depth = reaches
        .iter()
        .map(|reach| reach.depth)
        .min()
        .unwrap_or_default();
    let read = if let Some(read) = read {
        read
    } else if let Some(read) = read_pin(linked, pin, &reaches[0].place, depth).await? {
        read
    } else {
        return Ok(None);
    };
    if read.held.is_empty() || depth >= crate::state::MAX_LINK_DEPTH {
        return Ok(Some((read, Vec::new())));
    }
    let above_limit = reaches
        .iter()
        .filter(|reach| reach.depth < crate::state::MAX_LINK_DEPTH);
    let holders = futures::future::try_join_all(above_limit.map(async |reach| {
        let mount = match &reach.place {
            LinkPlace::Mounted(path) => Some(Mount {
                path: path.clone(),
                source: reach.source.path(context, &read.state).await?,
            }),
            LinkPlace::Unmounted { .. } => None,
        };
        Ok::<_, LinkError>(Holder {
            repository: linked.repository,
            mount,
            branch: reach.branch,
            depth: reach.depth,
            kept: reach.kept,
        })
    }))
    .await?;
    let revision = read.state.revision();
    let mut nested = Vec::new();
    for held in &read.held {
        let merged_onto = read.merged_onto.get(&held.link.local_node).copied();
        let before = nested.len();
        nested.extend(
            holders
                .iter()
                .map(|holder| held.reach(holder, revision, merged_onto))
                .filter(|reach| reach.place.mount_path().is_some()),
        );
        if !nested[before..].iter().any(|reach| reach.kept) {
            let kept = holders.iter().find(|holder| holder.kept);
            let unmounted = kept.or_else(|| holders.first().filter(|_| nested.len() == before));
            nested.extend(unmounted.map(|holder| held.reach(holder, revision, merged_onto)));
        }
    }
    Ok(Some((read, nested)))
}

/// The repositories of `reached` that links reach from the root of the walk without passing through
/// a repository that is `skipped`.
pub(crate) fn reachable_around<'a>(
    reached: impl IntoIterator<Item = &'a ReachedRepository>,
    skipped: impl Fn(RepositoryId) -> bool,
) -> HashSet<RepositoryId> {
    let by_id: HashMap<RepositoryId, &ReachedRepository> = reached
        .into_iter()
        .map(|linked| (linked.repository, linked))
        .collect();
    let mut pending: Vec<RepositoryId> = by_id
        .values()
        .filter(|linked| {
            !skipped(linked.repository) && linked.reaches.iter().any(|reach| reach.depth == 1)
        })
        .map(|linked| linked.repository)
        .collect();
    let mut reachable: HashSet<RepositoryId> = pending.iter().copied().collect();
    while let Some(holder) = pending.pop() {
        for &below in by_id[&holder].pins.iter().flat_map(|pin| &pin.linked) {
            if by_id.contains_key(&below) && !skipped(below) && reachable.insert(below) {
                pending.push(below);
            }
        }
    }
    reachable
}

/// The repositories a walk over nested links reached, the pins it read, and the places it followed
/// them through.
pub(crate) struct LinkWalk {
    root: RepositoryId,
    /// The repositories, in the order the walk first reached them.
    pub reached: Vec<ReachedRepository>,
    index: HashMap<RepositoryId, usize>,
    /// The pins read above the depth limit, whose links are followed.
    read: HashMap<(RepositoryId, Hash), Arc<PinRead>>,
    /// The places each pin was followed through.
    followed: HashMap<(RepositoryId, Hash, LinkPlace), FollowedPlace>,
}

/// How a walk followed a pin through a place.
struct FollowedPlace {
    /// Whether through a kept link.
    kept: bool,
    /// The least number of links from the root of the walk to it.
    depth: usize,
}

impl LinkWalk {
    /// A walk from the repository `root`, which has followed no link.
    pub(crate) fn new(root: RepositoryId) -> Self {
        Self {
            root,
            reached: Vec::new(),
            index: HashMap::new(),
            read: HashMap::new(),
            followed: HashMap::new(),
        }
    }

    /// Follows `bases`, each the position of a repository and a committed revision of it, through the
    /// place of each leading link that pins uncommitted changes to the revision, above the depth
    /// limit, as if they were undone. A place the walk followed the revision through already is left
    /// out. The links below don't lead.
    pub(crate) async fn follow_bases(
        &mut self,
        bases: impl IntoIterator<Item = (usize, Hash)>,
    ) -> Result<(), LinkError> {
        let mut level = Vec::new();
        for (position, base) in bases {
            let linked = &self.reached[position];
            let undone: Vec<LinkReach> = linked
                .reaches
                .iter()
                .filter(|reach| {
                    reach.leads
                        && reach.pin != base
                        && reach.depth < crate::state::MAX_LINK_DEPTH
                        && linked.base_of(reach.pin) == Some(base)
                })
                .map(|reach| reach.undone_to(base))
                .collect();
            for reach in undone {
                if self.unfollowed(&reach) {
                    let reaches = &mut self.reached[position].reaches;
                    level.push((position, reaches.len()));
                    reaches.push(reach);
                }
            }
        }
        self.follow(level).await
    }

    /// Whether the walk has yet to follow the pin of `reach` through its place, or has only through
    /// a link further in, or one not kept where this one is. Records the place as followed.
    fn unfollowed(&mut self, reach: &LinkReach) -> bool {
        let place = (reach.repository, reach.pin, reach.place.clone());
        let mut unfollowed = false;
        let followed = self.followed.entry(place).or_insert_with(|| {
            unfollowed = true;
            FollowedPlace {
                kept: reach.kept,
                depth: reach.depth,
            }
        });
        unfollowed |= (reach.kept && !followed.kept) || reach.depth < followed.depth;
        followed.kept |= reach.kept;
        followed.depth = followed.depth.min(reach.depth);
        unfollowed
    }

    /// Follows the links below `level`, each the position of a repository and of one of its links,
    /// level by level, so that a repository is first reached through the outermost link below
    /// `level` reaching it. The links of each repository are followed through every place it is
    /// reached at. Each distinct pin is read once, and again where it was read at the depth limit and
    /// is reached again, so the links of whichever pin an operation settles on are reached. The pins
    /// of one level are read [`MAX_CONCURRENT_LINK_TASKS`] at a time.
    ///
    /// Bounded by `MAX_LINK_DEPTH`, so a link cycle terminates. The root of the walk is never
    /// listed. A repository that refuses the caller is left out, with the repositories reached only
    /// through it, and one of those that a later call reaches is followed anew.
    ///
    /// Not an `async fn`, which would hold a second copy of its arguments.
    #[allow(clippy::manual_async_fn)]
    pub(crate) fn follow(
        &mut self,
        mut level: Vec<(usize, usize)>,
    ) -> impl Future<Output = Result<(), LinkError>> {
        async move {
            while !level.is_empty() {
                let pins = group_by(level, |&(position, reach)| {
                    (position, self.reached[position].reaches[reach].pin)
                });
                let follows = pins
                    .iter()
                    .map(|((position, pin), reaches)| {
                        let linked = &self.reached[*position];
                        let read = self.read.get(&(linked.repository, *pin)).cloned();
                        let reaches: Vec<&LinkReach> = reaches
                            .iter()
                            .map(|&(_, reach)| &linked.reaches[reach])
                            .collect();
                        follow_pin(linked, *pin, read, reaches)
                    })
                    .collect();
                // Boxed once a level, so a walk over no links holds none of the reads.
                let followed = Box::pin(try_join_links(follows)).await?;

                let mut next = Vec::new();
                let read = pins
                    .iter()
                    .zip(followed)
                    .filter_map(|(pinned, followed)| Some((pinned, followed?)));
                for (((position, pin), reaches), (read, nested)) in read {
                    let context = self.reached[*position].context.clone();
                    self.record((*position, *pin), reaches[0].1, read);
                    next.extend(self.add(&context, nested).await);
                }
                level = next;
            }

            let reachable = reachable_around(&self.reached, denied);
            if reachable.len() < self.reached.len() {
                self.reached
                    .retain(|linked| reachable.contains(&linked.repository));
                self.read
                    .retain(|(repository, _pin), _read| reachable.contains(repository));
                self.followed
                    .retain(|(repository, _pin, _place), _followed| reachable.contains(repository));
                self.index = self
                    .reached
                    .iter()
                    .enumerate()
                    .map(|(position, linked)| (linked.repository, position))
                    .collect();
            }
            Ok(())
        }
    }

    /// The repositories the walk reached, without the revisions it read.
    pub(crate) fn into_reached(self) -> Vec<ReachedRepository> {
        self.reached
    }

    /// Marks the pins that `root`, a revision of the root of the walk that the remote holds, links at
    /// any depth: a push uploads what a revision links before the revision.
    pub(crate) fn mark_pushed(&mut self, root: (RepositoryId, Hash)) {
        let mut marked = true;
        while marked {
            marked = false;
            for position in 0..self.reached.len() {
                for index in 0..self.reached[position].reaches.len() {
                    let reach = &self.reached[position].reaches[index];
                    let (holder, revision) = reach.holder;
                    let pushed = !reach.undone
                        && (reach.holder == root
                            || self.index.get(&holder).is_some_and(|&holder| {
                                let mut pins = self.reached[holder].pins.iter();
                                pins.any(|walked| walked.pin == revision && walked.pushed)
                            }));
                    let pin = reach.pin;
                    let mut pins = self.reached[position].pins.iter_mut();
                    if pushed
                        && let Some(walked) =
                            pins.find(|walked| walked.pin == pin && !walked.pushed)
                    {
                        (walked.pushed, marked) = (true, true);
                    }
                }
            }
        }
    }

    /// Finds the links that lead beside the kept ones: those held by the revision `start` answers for
    /// the repository holding them, unless the uncommitted changes to that revision replace them.
    /// Answers the positions of the repositories where that changes which links lead.
    pub(crate) fn lead(&mut self, start: impl Fn(RepositoryId) -> Option<Hash>) -> Vec<usize> {
        let mut changed = Vec::new();
        for position in 0..self.reached.len() {
            for index in 0..self.reached[position].reaches.len() {
                let reach = &self.reached[position].reaches[index];
                let (holder, revision) = reach.holder;
                let leads = reach.kept
                    || (start(holder) == Some(revision)
                        && self.index.get(&holder).is_some_and(|&holder| {
                            !self.reached[holder].replaces_link(revision, reach.repository)
                        }));
                if leads != reach.leads {
                    self.reached[position].reaches[index].leads = leads;
                    if changed.last() != Some(&position) {
                        changed.push(position);
                    }
                }
            }
        }
        changed
    }

    /// Takes every link of the outermost repositories that no link leads to as kept, and answers
    /// their positions, none where there is no such repository. A link counts where the walk reaches
    /// it from the root through links that revisions hold, or from the revision `start` answers, and
    /// not where it does only through one that [`Self::follow_bases`] made for another start.
    pub(crate) fn keep_outermost_unled(
        &mut self,
        start: impl Fn(RepositoryId) -> Option<Hash>,
    ) -> Vec<usize> {
        if self.reached.iter().all(ReachedRepository::is_led) {
            return Vec::new();
        }
        let mut held = HashSet::new();
        let mut before = None;
        while before != Some(held.len()) {
            before = Some(held.len());
            for reach in self.reached.iter().flat_map(|linked| &linked.reaches) {
                let (holder, revision) = reach.holder;
                if !reach.undone
                    && (reach.depth == 1
                        || start(holder) == Some(revision)
                        || held.contains(&reach.holder))
                {
                    held.insert((reach.repository, reach.pin));
                }
            }
        }
        let counts =
            |reach: &LinkReach| !reach.undone && held.contains(&(reach.repository, reach.pin));
        let depth_of = |linked: &ReachedRepository| {
            let counted = linked.reaches.iter().filter(|reach| counts(reach));
            let depth = counted.map(|reach| reach.depth).min();
            depth.filter(|_depth| !linked.is_led())
        };
        let outermost = self.reached.iter().filter_map(depth_of).min();
        let mut positions = Vec::new();
        for (position, linked) in self.reached.iter_mut().enumerate() {
            let depth = depth_of(linked);
            if depth.is_some() && depth == outermost {
                for reach in linked.reaches.iter_mut().filter(|reach| counts(reach)) {
                    (reach.kept, reach.leads) = (true, true);
                }
                positions.push(position);
            }
        }
        positions
    }

    /// Records `read`, the read of the pin `pin` of the repository at `position` through its link
    /// `reach`, unless the walk recorded it before with its links.
    fn record(&mut self, (position, pin): (usize, Hash), reach: usize, read: Arc<PinRead>) {
        let holder = &mut self.reached[position];
        let key = (holder.repository, pin);
        if self.read.contains_key(&key) {
            return;
        }
        let mut linked: Vec<RepositoryId> = read
            .held
            .iter()
            .map(|held| held.link.repository)
            .filter(|repository| *repository != self.root)
            .collect();
        linked.sort_unstable();
        linked.dedup();
        if let Some(walked) = holder.pins.iter_mut().find(|walked| walked.pin == pin) {
            (walked.linked, walked.followed) = (linked, read.followed);
        } else {
            let number = read.state.revision_number();
            let reconciled = holder.reaches[reach]
                .merged_onto
                .filter(|&pin| number == 0 && read.state.reconciles_divergent_history(pin));
            holder.pins.push(WalkedPin {
                pin,
                number,
                metadata: read.state.metadata_hash(),
                base: reconciled.unwrap_or_else(|| read.state.committed_revision()),
                reconciles: reconciled.is_some(),
                linked,
                followed: read.followed,
                pushed: false,
            });
        }
        if read.followed {
            self.read.insert(key, read);
        }
    }

    /// Records `reaches`, made from the revision of `holder` that holds them, returning the
    /// position of each repository and reach that [`Self::follow`] is to follow
    /// ([`Self::unfollowed`]).
    pub(crate) async fn add(
        &mut self,
        holder: &Arc<RepositoryContext>,
        mut reaches: Vec<LinkReach>,
    ) -> Vec<(usize, usize)> {
        reaches.retain(|reach| reach.repository != self.root);
        let mut new_repositories: Vec<RepositoryId> = reaches
            .iter()
            .map(|reach| reach.repository)
            .filter(|repository| !self.index.contains_key(repository))
            .collect();
        new_repositories.sort_unstable();
        new_repositories.dedup();
        let contexts = futures::future::join_all(
            new_repositories
                .iter()
                .map(|repository| holder.to_link_context(*repository)),
        )
        .await;
        for (repository, context) in new_repositories.into_iter().zip(contexts) {
            self.index.insert(repository, self.reached.len());
            self.reached.push(ReachedRepository {
                repository,
                context,
                reaches: Vec::new(),
                pins: Vec::new(),
            });
        }

        let mut unfollowed = Vec::new();
        for reach in reaches {
            let position = self.index[&reach.repository];
            let follow = self.unfollowed(&reach);
            let reaches = &mut self.reached[position].reaches;
            if follow {
                unfollowed.push((position, reaches.len()));
            }
            reaches.push(reach);
        }
        unfollowed
    }
}

/// Refuses mounting `link` at `mount`, which the refusal names, below `holders`, the repositories
/// holding the mount, where it is one of them.
pub async fn refuse_link_into_holder(
    link: &Arc<RepositoryContext>,
    holders: &[RepositoryId],
    mount: &str,
) -> Result<(), LinkError> {
    if holders.contains(&link.id) {
        return Err(link_cycle(mount, std::slice::from_ref(link)).await);
    }
    Ok(())
}

/// Refuses mounting `state`, a revision of `link`, at `mount`, which the refusal names, below
/// `holders` where a revision reached from it through its links, followed or not, up to
/// `MAX_LINK_DEPTH` deep, links one of them. A linked repository that refuses the caller is
/// skipped, with what only it links.
///
/// Unlike [`collect_with_context`], it follows links that don't auto-follow and links back to the
/// root of the walk, and reads no mount paths.
pub async fn refuse_link_cycle(
    link: &Arc<RepositoryContext>,
    state: &State,
    holders: &[RepositoryId],
    mount: &str,
) -> Result<(), LinkError> {
    // Each revision read, with the position of the one linking it, to name the loop.
    let mut trail: Vec<(Arc<RepositoryContext>, Option<usize>)> = vec![(link.clone(), None)];
    let mut read = HashSet::from([(link.id, state.revision())]);
    let mut contexts = HashMap::from([(link.id, link.clone())]);
    let mut level = vec![(
        0,
        state
            .link_list(link.clone())
            .await
            .forward_with::<LinkError, _>(|| unreachable(link.id))?,
    )];
    for depth in 1..=state::MAX_LINK_DEPTH {
        let mut reached = Vec::new();
        let mut unconnected = HashMap::new();
        for (holder, links) in level {
            for row in links {
                if holders.contains(&row.repository) {
                    let mut cycle = vec![link.to_link_context(row.repository).await];
                    let mut position = Some(holder);
                    while let Some(at) = position {
                        cycle.push(trail[at].0.clone());
                        position = trail[at].1;
                    }
                    cycle.reverse();
                    return Err(link_cycle(mount, &cycle).await);
                }
                if depth < state::MAX_LINK_DEPTH && read.insert((row.repository, row.signature)) {
                    if !contexts.contains_key(&row.repository) {
                        unconnected
                            .entry(row.repository)
                            .or_insert_with(|| trail[holder].0.clone());
                    }
                    reached.push((holder, row.repository, row.signature));
                }
            }
        }
        if reached.is_empty() {
            break;
        }
        let connected = futures::stream::iter(unconnected)
            .map(|(linked, holder)| async move { (linked, holder.to_link_context(linked).await) })
            .buffered(MAX_CONCURRENT_LINK_TASKS)
            .collect::<Vec<_>>()
            .await;
        contexts.extend(connected);

        let reads = reached
            .into_iter()
            .map(|(holder, linked, pin)| {
                let context = contexts[&linked].clone();
                trail.push((context.clone(), Some(holder)));
                let position = trail.len() - 1;
                async move {
                    let Some(state) =
                        skip_denied((linked, mount), State::deserialize(context.clone(), pin))
                            .await
                            .forward_with::<LinkError, _>(|| unreachable(linked))?
                    else {
                        return Ok((position, Vec::new()));
                    };
                    let links = state
                        .link_list(context)
                        .await
                        .forward_with::<LinkError, _>(|| unreachable(linked))?;
                    Ok::<_, LinkError>((position, links))
                }
            })
            .collect();
        level = Box::pin(try_join_links(reads)).await?;
    }
    Ok(())
}

/// The refusal of a link at `mount` closing `cycle`, the repositories from the one it links to the
/// one it links into itself.
async fn link_cycle(mount: &str, cycle: &[Arc<RepositoryContext>]) -> LinkError {
    let labels = futures::future::join_all(cycle.iter().map(repository_label)).await;
    let repeated = labels.last().map_or("", String::as_str);
    let reason = if labels.len() > 1 {
        format!(
            "link at {mount} would link {repeated} into itself: {}",
            labels.join(" -> ")
        )
    } else {
        format!("link at {mount} would link {repeated} into itself")
    };
    InvalidArguments { reason }.into()
}

/// The name and ID of `repository`, or its ID where its name can't be read.
async fn repository_label(repository: &Arc<RepositoryContext>) -> String {
    let name = async {
        let hash = crate::repository::metadata_hash(repository.clone())
            .await
            .ok()?;
        crate::repository::metadata(repository.clone(), hash)
            .await
            .ok()
            .map(|metadata| metadata.name)
    }
    .await;
    match name {
        Some(name) if !name.is_empty() => format!("{name} ({})", repository.id),
        _ => repository.id.to_string(),
    }
}

/// Resolves the link mounted at `path` for a cascade scoped to one link.
///
/// Naming a link that opted out of following the parent's branches is refused
/// rather than honoured: the cascade that would have put the branch there never
/// ran, so acting on it would delete a branch this repository never created.
pub async fn find_with_context(
    repository: Arc<RepositoryContext>,
    path: &str,
) -> Result<LinkTarget, LinkError> {
    let (state, _parent_branch) = current_or_staged_state(repository.clone()).await?;
    let resolved = resolve_link_at_path(&state, repository, path).await?;

    if !resolved.link_reference.auto_follows() {
        return Err(InvalidArguments {
            reason: format!("link at {path} does not follow the parent's branches"),
        }
        .into());
    }

    Ok(LinkTarget {
        repository: resolved.link_context.id,
        context: resolved.link_context,
    })
}

/// The staged state when there is one, otherwise the current state, together
/// with the branch they belong to.
pub(crate) async fn current_or_staged_state(
    repository: Arc<RepositoryContext>,
) -> Result<(Arc<State>, BranchId), LinkError> {
    let (current, staged, branch) = State::deserialize_current_and_staged(repository)
        .await
        .forward::<LinkError>("Failed deserializing state")?;

    Ok((staged.unwrap_or(current), branch))
}

/// The revision `pin` names in `link`, the repository linked at `path`, and the branch it is taken
/// on. Refuses a revision that is not one of the linked repository's
/// ([`is_revision_of`]), `held` being the pins of its mounts.
pub async fn resolve_pin(
    link: Arc<RepositoryContext>,
    pin: String,
    path: &RelativePath,
    held: &[Hash],
) -> Result<(Hash, Context), LinkError> {
    let (pin_signature, named_branch) = revision::resolve_revision(
        link.clone(),
        pin,
        revision::ImpliedBranch::Current,
        execution_context().globals().search_location(),
    )
    .await
    .forward::<LinkError>("Invalid pin specified")
    .forward_with::<LinkError, _>(|| unreachable(link.id))?;

    refuse_revision_of_another(&link, pin_signature, path, held).await?;

    // A caller that tracks a branch of its own overrides the branch pinned here.
    let pin_branch = revision::resolved_branch(link.clone(), pin_signature, named_branch)
        .await
        .forward::<LinkError>("Invalid pin specified")
        .forward_with::<LinkError, _>(|| unreachable(link.id))?;

    lore_debug!("Resolved link pin with revision {pin_signature} on branch {pin_branch}");

    Ok((pin_signature, pin_branch))
}

/// Fails with `RevisionNotFound`, naming `revision` and `path` alone, unless `revision` is a
/// revision of `link`, the repository linked at `path` ([`is_revision_of`]).
pub(crate) async fn refuse_revision_of_another(
    link: &Arc<RepositoryContext>,
    revision: Hash,
    path: &RelativePath,
    held: &[Hash],
) -> Result<(), LinkError> {
    if Box::pin(is_revision_of(link, revision, held)).await? {
        return Ok(());
    }
    Err(RevisionNotFound {
        revision: format!("{revision} in the repository linked at '{path}'"),
    }
    .into())
}

/// Whether `revision` is a revision of `link`'s repository: one its remote holds, one of `held`,
/// or a local revision whose history, read from the local store alone and at most
/// [`branch::MAX_DIVERGENT_HISTORY_LENGTH`] revisions back, reaches one of those. The remote is
/// asked first, so a caller it refuses is refused even for a pinned revision, and its partition
/// answers only for its own repository's revisions.
#[lore_macro::test_pub]
async fn is_revision_of(
    link: &Arc<RepositoryContext>,
    revision: Hash,
    held: &[Hash],
) -> Result<bool, LinkError> {
    if remote_holds_any(link, vec![revision]).await? || held.contains(&revision) {
        return Ok(true);
    }

    let local = link.to_local_link_context(link.id);
    let mut ancestors = Vec::new();
    let mut next = revision;
    let cancellation = CancellationCheck::current();
    while ancestors.len() < branch::MAX_DIVERGENT_HISTORY_LENGTH {
        cancellation.check()?;
        let state = match State::deserialize(local.clone(), next).await {
            Ok(state) => state,
            Err(err) if err.is_cancelled() => {
                return Err(err).forward_any::<LinkError>("reading the history of a pin");
            }
            Err(err) => {
                lore_debug!("Stopped reading the history of {next}: {err}");
                break;
            }
        };
        next = state.parent_self();
        if next.is_zero() {
            break;
        }
        if held.contains(&next) {
            return Ok(true);
        }
        ancestors.push(next);
    }
    remote_holds_any(link, ancestors).await
}

/// Whether the remote holds any of `revisions` in the repository of `link`. None are asked about
/// where there are none.
pub(crate) async fn remote_holds_any(
    link: &Arc<RepositoryContext>,
    revisions: Vec<Hash>,
) -> Result<bool, LinkError> {
    if revisions.is_empty() {
        return Ok(false);
    }
    let remote = link
        .remote()
        .await
        .forward_with::<LinkError, _>(|| unreachable(link.id))?;
    let queried = branch::push::query_revisions_on_remote(
        link,
        revisions,
        remote.environment.max_query_batch(),
    )
    .await
    .forward_any_with::<LinkError, _>(|| unreachable(link.id))?;
    Ok(!queried.present.is_empty())
}

/// The subtree a link exposes once a change to it lands.
///
/// A link's mount is a node of the revision it pins, and node ids differ between revisions, so it
/// has to be found again whenever the pin moves.
#[derive(Clone, Copy)]
pub enum LinkMountSource {
    /// The path the link exposes today, found again in the revision the link moves to.
    SamePath,
    /// A node of the revision the link moves to.
    Node(NodeID),
}

/// What to realize at a mount: the revisions the pin moves between, the node the mount stands at
/// in the one it leaves, and the subtree it exposes once it lands.
#[derive(Clone)]
pub struct LinkPinRealizeTarget {
    pub link_path: RelativePath,
    pub old_signature: Hash,
    pub new_signature: Hash,
    pub current_node: NodeID,
    pub mount_source: LinkMountSource,
}

/// A link pin move read against the two revisions it moves between.
#[lore_macro::test_pub]
pub(crate) struct ResolvedLinkPin {
    link_path: RelativePath,
    new_signature: Hash,
    state_current: Arc<State>,
    state_target: Arc<State>,
    node_current: NodeID,
    /// The node the link exposes in the revision it moves to.
    pub(crate) node_target: NodeID,
}

impl ResolvedLinkPin {
    /// A node id is only meaningful in the revision it was read from, so a mount named by the
    /// revision it leaves is carried across ([`carry_mount`]).
    pub(crate) async fn resolve(
        link_context: &Arc<RepositoryContext>,
        target: LinkPinRealizeTarget,
    ) -> Result<Self, LinkError> {
        let LinkPinRealizeTarget {
            link_path,
            old_signature,
            new_signature,
            current_node,
            mount_source,
        } = target;

        let (state_current, state_target) = tokio::try_join!(
            State::deserialize(link_context.clone(), old_signature),
            State::deserialize(link_context.clone(), new_signature),
        )
        .forward::<LinkError>("Failed deserializing state")?;

        let node_target = match mount_source {
            LinkMountSource::Node(node) => node,
            LinkMountSource::SamePath => {
                carry_mount(link_context, &state_current, current_node, &state_target)
                    .await
                    .forward::<LinkError>("Failed resolving the subtree a link exposes")?
            }
        };

        Ok(Self {
            link_path,
            new_signature,
            state_current,
            state_target,
            node_current: current_node,
            node_target,
        })
    }
}

/// Updates a link pin in the block tree and link registry for a pre-resolved node.
///
/// Writes `new_signature` to the module node's `address.hash` in the block tree
/// and calls `link_update` to update the link registry. This is the common pattern
/// used after any operation that changes a linked repository's revision (branch
/// creation, stage, commit, unstage).
pub async fn update_link_pin_by_node(
    state: &Arc<State>,
    repository: Arc<RepositoryContext>,
    link_repo_id: RepositoryId,
    branch: BranchId,
    new_signature: Hash,
    node_id: NodeID,
) -> Result<(), StateError> {
    // A sequence of `update_link_pin_by_node` -> `serialize` -> `update_link_pin_by_node` ->
    // `serialize`, which `merge_resolve` runs resolving several paths inside a link in one CLI
    // invocation, writes each pin: the save's release leaves the block clean, so the next repin
    // registers it again (`node_set_link_target`).
    state
        .node_set_link_target(&repository, node_id, LinkPin::Revision(new_signature))
        .await?;

    state
        .link_update(repository, link_repo_id, branch, new_signature, node_id)
        .await
}

/// [`update_link_pin_by_node`], then `mark` on the link node and up to the root.
pub async fn repin_link_node(
    state: &Arc<State>,
    repository: Arc<RepositoryContext>,
    link_repo_id: RepositoryId,
    branch: BranchId,
    new_signature: Hash,
    node_id: NodeID,
    mark: NodeFlags,
) -> Result<(), StateError> {
    update_link_pin_by_node(
        state,
        repository.clone(),
        link_repo_id,
        branch,
        new_signature,
        node_id,
    )
    .await?;
    if mark.intersects(NodeFlags::StagedBits) {
        state
            .node_mark(&repository, node_id, Mark::staged(mark, true))
            .await
    } else {
        state
            .node_mark(
                &repository,
                node_id,
                Mark::dirty(mark, Ext::Set(NodeExtFlags::NoFlags), true),
            )
            .await
    }
}

/// The move of a mount to another revision of its linked repository ([`read_mount_repin`]): its
/// link node, the address it takes, and the revision and node of the linked repository it exposed
/// before and exposes once moved.
#[lore_macro::test_pub]
#[derive(Clone)]
pub struct RepinnedMount {
    pub(crate) link_node: NodeID,
    /// The directory holding the link node.
    pub(crate) parent: NodeID,
    /// The link node's address once moved: the revision it moves to, and the linked repository.
    pub(crate) address: Address,
    pub(crate) old_state: Arc<State>,
    pub(crate) old_child: NodeID,
    pub(crate) new_state: Arc<State>,
    pub(crate) child: NodeID,
}

impl RepinnedMount {
    /// The pin the link node takes ([`State::node_set_link_target`]).
    pub fn target(&self) -> LinkPin {
        LinkPin::Whole {
            address: self.address,
            child: self.child,
        }
    }

    /// The move of this mount, which the working tree holds at `link_path`, to realize.
    pub(crate) fn pin(&self, link_path: RelativePath) -> ResolvedLinkPin {
        ResolvedLinkPin {
            link_path,
            new_signature: self.new_state.revision(),
            state_current: self.old_state.clone(),
            state_target: self.new_state.clone(),
            node_current: self.old_child,
            node_target: self.child,
        }
    }
}

/// Pins every mount of `link_repository_id` in `state` at `signature` on the stored `branch`, and
/// answers the mounts that moved.
///
/// The pin is held twice, in the registry row and in the link node, so both are rewritten for
/// every mount. Each moved mount exposes the folder it exposed before ([`carry_mount`]). Fails
/// with [`LinkPinsDiverge`](crate::errors::LinkPinsDiverge) where the mounts carry different
/// flags, before any link node is rewritten.
#[lore_macro::test_pub]
pub(crate) async fn repin_repository(
    state: &Arc<State>,
    repository: Arc<RepositoryContext>,
    link_repository_id: RepositoryId,
    signature: Hash,
    branch: BranchId,
) -> Result<Vec<RepinnedMount>, StateError> {
    let rows = state
        .link_repin(
            repository.clone(),
            link_repository_id,
            branch,
            signature,
            |_| true,
        )
        .await?;
    state
        .check_link_rows_agree(
            &repository,
            &rows,
            &[link_repository_id],
            LinkPinAgreement::Rows,
        )
        .await?;
    let link_context = repository.to_link_context(link_repository_id).await;
    let mut states = Vec::new();
    let mut repinned = Vec::with_capacity(rows.len());
    for row in rows {
        let link_node = row.local_node();
        let node = state.node(repository.clone(), link_node).await?;
        let Some(mount) =
            read_mount_repin(&link_context, link_node, &node, signature, &mut states).await?
        else {
            continue;
        };
        state
            .node_set_link_target(&repository, link_node, mount.target())
            .await?;
        repinned.push(mount);
    }
    Ok(repinned)
}

/// The move to `signature` of the mount at `link_node`, whose record is `node`: the node of
/// `signature` at the path the mount exposes in the revision it pins ([`carry_mount`]), each
/// revision of `link_context` read once into `states`. `None` where the mount pins `signature`
/// already. Reads, and writes nothing.
pub async fn read_mount_repin(
    link_context: &Arc<RepositoryContext>,
    link_node: NodeID,
    node: &Node,
    signature: Hash,
    states: &mut Vec<Arc<State>>,
) -> Result<Option<RepinnedMount>, StateError> {
    if node.address.hash == signature {
        return Ok(None);
    }
    let source = revision_state(states, link_context, node.address.hash).await?;
    let target = revision_state(states, link_context, signature).await?;
    let child = carry_mount(link_context, &source, node.child, &target).await?;
    Ok(Some(RepinnedMount {
        link_node,
        parent: node.parent,
        address: Address {
            hash: signature,
            ..node.address
        },
        old_state: source,
        old_child: node.child,
        new_state: target,
        child,
    }))
}

/// Pins at `signature` the mounts of `link_repository_id` in `state` that `only` selects, and
/// answers their link nodes. `signature` is staged on the revisions they pin, so it keeps the node
/// ids of each, and every mount keeps the node it exposes.
///
/// With `realize_in`, the working tree takes the move of each mount in the view through that
/// operation, verified at every mount before any is realized, where the caller can read the
/// repository.
#[lore_macro::test_pub]
pub(crate) async fn repin_staged_mounts(
    state: &Arc<State>,
    repository: &Arc<RepositoryContext>,
    link_repository_id: RepositoryId,
    branch: BranchId,
    signature: Hash,
    only: impl Fn(&LinkReference) -> bool,
    realize_in: Option<&Arc<InstanceWriteOperationImpl>>,
) -> Result<Vec<NodeID>, StateError> {
    let rows = state
        .link_repin(
            repository.clone(),
            link_repository_id,
            branch,
            signature,
            only,
        )
        .await?;
    if let Some(operation) = realize_in
        && can_read(repository, link_repository_id)
    {
        let link_context = repository.to_link_context(link_repository_id).await;
        let pins = try_join_links(
            rows.iter()
                .map(|row| staged_mount_move(state, repository, &link_context, row, signature))
                .collect(),
        )
        .await
        .forward::<StateError>("Failed to read the moves of the repinned mounts")?;
        let pins: Vec<_> = pins.into_iter().flatten().collect();
        realize_resolved_link_pins_in_operation(operation, repository.clone(), &pins)
            .await
            .forward::<StateError>("Failed to realize the repinned mounts")?;
    }
    let mut mounts = Vec::with_capacity(rows.len());
    for row in rows {
        state
            .node_set_link_target(repository, row.local_node(), LinkPin::Revision(signature))
            .await?;
        mounts.push(row.local_node());
    }
    Ok(mounts)
}

/// The move to `signature`, a revision staged on the one it pins, of the mount `row` names in
/// `state`, with the link context it realizes through. `None` where the view leaves the mount out
/// or the pin does not move.
async fn staged_mount_move(
    state: &State,
    repository: &Arc<RepositoryContext>,
    link_context: &Arc<RepositoryContext>,
    row: &LinkReference,
    signature: Hash,
) -> Result<Option<(Arc<RepositoryContext>, ResolvedLinkPin)>, LinkError> {
    let (path, node) = tokio::try_join!(
        state.node_path(repository.clone(), row.local_node()),
        state.node(repository.clone(), row.local_node()),
    )
    .forward::<LinkError>("Failed to read a link")?;
    let Ok(link_path) = RelativePath::from_str(&path);
    if node.address.hash == signature
        || repository
            .filter
            .excludes_tree(&link_path, true, FilterMode::View)
    {
        return Ok(None);
    }
    let pin = ResolvedLinkPin::resolve(
        link_context,
        LinkPinRealizeTarget {
            link_path,
            old_signature: node.address.hash,
            new_signature: signature,
            current_node: node.child,
            mount_source: LinkMountSource::Node(node.child),
        },
    )
    .await?;
    Ok(Some((link_context.clone(), pin)))
}

/// Selects the mounts a change to `linked`, the state its mounts share, moves: those of `holding`,
/// and those pinning the revision it was opened at where that is uncommitted. The others keep the
/// committed pin until a commit moves them.
#[lore_macro::test_pub]
pub(crate) fn sharing_mounts<'a>(
    linked: &State,
    holding: &'a [NodeID],
) -> impl Fn(&LinkReference) -> bool + 'a {
    let uncommitted = (linked.revision_number() == 0).then(|| linked.revision());
    move |row| holding.contains(&row.local_node()) || uncommitted == Some(row.signature())
}

/// Whether another mount of `link`'s repository in `links`, the registry of `state`, pins one of
/// `pins` and exposes the node `link` exposes: a marker cleared against one working tree copy of a
/// folder may stand for a change in the other, so neither clears it.
pub(crate) async fn shares_mounted_node(
    repository: &Arc<RepositoryContext>,
    state: &State,
    links: &[LinkReference],
    link: LinkReference,
    pins: &[Hash],
) -> Result<bool, StateError> {
    Ok(!mounts_sharing_node(repository, state, links, link, pins)
        .await?
        .is_empty())
}

/// The link nodes of the other mounts [`shares_mounted_node`] looks for.
pub(crate) async fn mounts_sharing_node(
    repository: &Arc<RepositoryContext>,
    state: &State,
    links: &[LinkReference],
    link: LinkReference,
    pins: &[Hash],
) -> Result<Vec<NodeID>, StateError> {
    let mounted = async |node| {
        state
            .node(repository.clone(), node)
            .await
            .map(|node| node.child)
    };
    let others: Vec<NodeID> = links
        .iter()
        .filter(|other| {
            other.repository() == link.repository()
                && pins.contains(&other.signature())
                && other.local_node() != link.local_node()
        })
        .map(LinkReference::local_node)
        .collect();
    let (child, mounts) = futures::future::try_join(
        mounted(link.local_node()),
        futures::future::try_join_all(others.iter().map(|&other| mounted(other))),
    )
    .await?;
    Ok(others
        .into_iter()
        .zip(mounts)
        .filter_map(|(other, mounted)| (mounted == child).then_some(other))
        .collect())
}

/// The mounts of `walked`, link nodes of `parent_state` mounting `linked`, below which `linked`
/// holds a staged or dirty node: a walk through a mount below which the shared state holds no
/// change keeps its pin.
pub(crate) async fn mounts_holding_changes(
    (parent_repository, parent_state): (&Arc<RepositoryContext>, &State),
    (linked_repository, linked): (&Arc<RepositoryContext>, &State),
    walked: &[NodeID],
) -> Result<Vec<NodeID>, StateError> {
    let held = futures::future::try_join_all(walked.iter().map(async |&link_node| {
        let mounted = parent_state
            .node(parent_repository.clone(), link_node)
            .await?
            .child;
        linked
            .node_has_staged_or_dirty_children(linked_repository.clone(), mounted)
            .await
    }))
    .await?;
    Ok(walked
        .iter()
        .zip(held)
        .filter_map(|(&link_node, held)| held.then_some(link_node))
        .collect())
}

/// The mount of `link_repository_id` among `rows` of `state` that [`repin_repository`] couldn't
/// move to `signature`, as the path of the folder it exposes is no folder there.
pub(crate) async fn mount_missing_at(
    state: &State,
    repository: &Arc<RepositoryContext>,
    rows: &[LinkReference],
    link_repository_id: RepositoryId,
    signature: Hash,
) -> Result<Option<NodeID>, StateError> {
    let link_context = repository.to_link_context(link_repository_id).await;
    let mut states = Vec::new();
    for row in rows
        .iter()
        .filter(|row| row.repository() == link_repository_id)
    {
        let node = state.node(repository.clone(), row.local_node()).await?;
        if node.address.hash == signature {
            continue;
        }
        let source = revision_state(&mut states, &link_context, node.address.hash).await?;
        let target = revision_state(&mut states, &link_context, signature).await?;
        match carry_mount(&link_context, &source, node.child, &target).await {
            Err(err) if err.is_invalid_path() => return Ok(Some(row.local_node())),
            carried => carried?,
        };
    }
    Ok(None)
}

/// `revision` of `link_context`, read once into `states`.
async fn revision_state(
    states: &mut Vec<Arc<State>>,
    link_context: &Arc<RepositoryContext>,
    revision: Hash,
) -> Result<Arc<State>, StateError> {
    if let Some(state) = states.iter().find(|state| state.revision() == revision) {
        return Ok(state.clone());
    }
    let state = State::deserialize(link_context.clone(), revision).await?;
    states.push(state.clone());
    Ok(state)
}

/// The folder of `target` at the path `node` has in `source`. A revision numbers its nodes as it
/// pleases, so a mount is carried across revisions by path; fails with [`InvalidPath`] where
/// `target` holds no folder there to mount, and with [`NodeNotFound`] where `source` holds no
/// folder at `node`.
async fn carry_mount(
    link_context: &Arc<RepositoryContext>,
    source: &State,
    node: NodeID,
    target: &State,
) -> Result<NodeID, StateError> {
    if node == ROOT_NODE {
        return Ok(ROOT_NODE);
    }
    // `link_source_path` spells a node `source` does not hold as the root, which would mount the
    // whole linked repository.
    if !source
        .holds_node(link_context, node, LoreNodeType::Directory)
        .await?
    {
        return Err(NodeNotFound.into());
    }
    let path = link_source_path(link_context.clone(), source, node).await?;
    let invalid = || InvalidPath {
        path: path.to_string(),
    };
    let found = match target
        .locate_node(link_context.clone(), path.as_str())
        .await
    {
        Err(err) if err.is_node_not_found() => {
            return Err(StateError::InvalidPath(
                invalid().chain_err_from(err, "finding the folder a mount exposes"),
            ));
        }
        found => found?.own_node(),
    };
    let Some(child) = found else {
        return Err(invalid().into());
    };
    if !target
        .holds_node(link_context, child, LoreNodeType::Directory)
        .await?
    {
        return Err(invalid().into());
    }
    Ok(child)
}

/// A linked repository's state, with the context reaching it.
pub type LinkedState = (Arc<RepositoryContext>, Arc<State>);

/// What a linked staged state holds below its root, a merge, cherry-pick or revert in progress
/// counting as staged, which decides how [`settle_linked_staged_state`] pins its link.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LinkedStagedContent {
    /// At least one dirty marker, with or without staged nodes.
    Dirty,
    /// Staged nodes, or a merge, cherry-pick or revert in progress, and no dirty marker.
    Staged,
    /// Neither.
    Empty,
}

impl LinkedStagedContent {
    /// What `state` holds below its root. A node that cannot be read counts as holding a marker,
    /// so the link keeps its pin.
    pub async fn of(state: &Arc<State>, repository: &Arc<RepositoryContext>) -> Self {
        if state
            .node_has_dirty_children(repository.clone(), ROOT_NODE)
            .await
            .unwrap_or(true)
        {
            LinkedStagedContent::Dirty
        } else if state.is_merge_or_cherry_pick_or_revert()
            || state
                .node_has_staged_children(repository.clone(), ROOT_NODE)
                .await
                .unwrap_or(true)
        {
            LinkedStagedContent::Staged
        } else {
            LinkedStagedContent::Empty
        }
    }
}

/// Pin the mounts of `linked` in `state` that `only` selects by what `linked` holds, and answer
/// their link nodes.
///
/// A state holding anything is serialized on the committed revision it derives from, so a commit
/// can restore that revision from the pin alone, and a link keeps its dirty flag only while a
/// marker remains below it. An empty state has nothing to pin, so the links go back to that
/// revision.
pub async fn settle_linked_staged_state(
    state: &Arc<State>,
    repository: Arc<RepositoryContext>,
    only: impl Fn(&LinkReference) -> bool,
    branch: BranchId,
    (linked_repository, linked_state): &LinkedState,
    content: LinkedStagedContent,
    token: &RepositoryWriteToken,
) -> Result<Vec<NodeID>, StateError> {
    let committed = linked_state.committed_revision();
    let signature = if content == LinkedStagedContent::Empty {
        committed
    } else {
        linked_state.reparent_onto(committed);
        linked_state
            .serialize(linked_repository.clone(), token)
            .await?
    };

    let mounts = repin_staged_mounts(
        state,
        &repository,
        linked_repository.id,
        branch,
        signature,
        only,
        None,
    )
    .await?;
    for &mount in &mounts {
        if content == LinkedStagedContent::Dirty
            && linked_state
                .node_has_dirty_children(
                    linked_repository.clone(),
                    state.node(repository.clone(), mount).await?.child,
                )
                .await?
        {
            state
                .node_mark(
                    &repository,
                    mount,
                    Mark::dirty(NodeFlags::Dirty, Ext::Set(NodeExtFlags::NoFlags), true),
                )
                .await?;
        } else {
            state.node_clear(&repository, mount, Clear::Dirty).await?;
        }
    }
    Ok(mounts)
}

/// Staged content a reset would discard, or a staged link holding none the caller can read, at the
/// path the working tree holds it at.
#[lore_macro::test_pub]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StagedContent {
    /// A node staged in its own right.
    Node(RelativePath),
    /// The mount of a link a merge, cherry-pick or revert is in progress in.
    Merge(RelativePath),
    /// The mount of a staged link holding no staged content the caller can read, as a link staged
    /// for its own change alone, such as a change of its pin, does.
    Link(RelativePath),
}

/// Whether a reset walk leaves out `path` of `repository`, as the view drops it there, past which
/// nothing is reset: a forced walk leaves out nothing.
pub(crate) fn walk_skips(
    repository: &RepositoryContext,
    path: &RelativePath,
    is_directory: bool,
) -> bool {
    !execution_context().globals().force()
        && repository
            .filter
            .excludes_tree(path, is_directory, FilterMode::View)
}

/// The first node staged in its own right below `node` of `state`, a state of `repository` the
/// working tree holds at `path`, then inside the staged links below it, by mount path, or the
/// mount of one a merge, cherry-pick or revert is in progress in ([`staged_content_in_link`]),
/// `depth` links below the top. A node the walk leaves out ([`walk_skips`]) counts only inside a
/// link: putting a link back detaches its staged state whatever the view leaves out. Where it finds
/// none at the top, it answers the first of those links by mount path that the walk does not leave
/// out ([`StagedContent::Link`]). It checks for a cancel before it resolves the path of each node
/// and each staged link it found.
#[lore_macro::test_pub]
pub(crate) async fn staged_content_below(
    tracker: &LinkTracker,
    (repository, state): (&Arc<RepositoryContext>, &Arc<State>),
    (node, path): (NodeID, &RelativePath),
    depth: usize,
) -> Result<Option<StagedContent>, StateError> {
    let (mut links, mut found) = (Vec::new(), Vec::new());
    state
        .staged_content_or_links(repository.clone(), node, &mut links, &mut found)
        .await?;
    let path_of = async |found| -> Result<RelativePath, StateError> {
        Ok(state
            .node_path_below(repository.clone(), found, node)
            .await?
            .filter(|below| !below.is_empty())
            .map_or_else(|| path.clone(), |below| path.join(below.as_str())))
    };
    for found in found {
        check_cancelled()?;
        let found_path = path_of(found).await?;
        let is_directory = state.node(repository.clone(), found).await?.is_directory();
        if depth > 0 || !walk_skips(repository, &found_path, is_directory) {
            return Ok(Some(StagedContent::Node(found_path)));
        }
    }
    let mut mounts = Vec::with_capacity(links.len());
    for link in links {
        check_cancelled()?;
        mounts.push((path_of(link).await?, link));
    }
    mounts.sort_unstable_by(|(a, _), (b, _)| a.as_str().cmp(b.as_str()));
    mounts.dedup_by_key(|(_, link)| *link);
    let found = try_join_links(
        mounts
            .iter()
            .map(|(mount, link)| {
                staged_content_in_link(tracker, (repository, state), *link, mount, depth)
            })
            .collect(),
    )
    .await?;
    let content = found.into_iter().flatten().next();
    if content.is_some() || depth > 0 {
        return Ok(content);
    }
    Ok(mounts
        .into_iter()
        .map(|(mount, _)| mount)
        .find(|mount| !walk_skips(repository, mount, true))
        .map(StagedContent::Link))
}

/// The first node staged in its own right inside the link `link` of `state`, mounted at `mount`,
/// in the staged state its mounts share ([`LinkTracker::track`]), or the merge, cherry-pick or
/// revert in progress there. A link staged for its own change alone holds none, and nothing is
/// read past [`state::MAX_LINK_DEPTH`] links nor of a repository the caller cannot read.
pub(crate) async fn staged_content_in_link(
    tracker: &LinkTracker,
    (repository, state): (&Arc<RepositoryContext>, &Arc<State>),
    link: NodeID,
    mount: &RelativePath,
    depth: usize,
) -> Result<Option<StagedContent>, StateError> {
    let pin = state.node(repository.clone(), link).await?.linked_node();
    if depth >= state::MAX_LINK_DEPTH || !repository.can_read_link(pin.repository) {
        return Ok(None);
    }
    let read = async {
        let linked_state = tracker
            .track((repository, state), link, pin.repository, pin.revision)
            .await?;
        if linked_state.is_merge_or_cherry_pick_or_revert() {
            return Ok(Some(StagedContent::Merge(mount.clone())));
        }
        let linked_repository = repository.to_link_context(pin.repository).await;
        Box::pin(staged_content_below(
            tracker,
            (&linked_repository, &linked_state),
            (pin.node, mount),
            depth + 1,
        ))
        .await
    };
    Ok(skip_denied((pin.repository, mount), read).await?.flatten())
}

/// One level of a resolved link chain: a parent repository and the link node
/// mounting a child. Carries the parent's mutable staged state so mutations
/// made deeper in the chain accumulate before reserialization.
pub struct LinkChainLevel {
    pub repository: Arc<RepositoryContext>,
    pub state: Arc<State>,
    pub link_node_id: NodeID,
    pub child_repository_id: RepositoryId,
    /// The branch the link resolves to.
    pub branch: BranchId,
    /// The branch the link row stores, per [`state::LinkReference::branch_to_store`].
    pub stored_branch: BranchId,
    /// Child's committed pin; used as parent-self when reserializing.
    pub old_signature: Hash,
    /// Where the instance's working tree mounts the child.
    pub mount: RelativePath,
    /// The node of the child's state the link exposes at `mount`.
    pub child_node: NodeID,
    /// The child's committed state, at `old_signature`.
    pub current_child: Arc<State>,
    /// Whether the link follows its parent onto the branches made from it
    /// ([`LinkReference::auto_follows`]).
    pub auto_follows: bool,
}

/// A link path resolved through zero or more link boundaries. `levels` is empty
/// for a plain top-level path, in which case `innermost` maps the caller's
/// top-level staged state.
pub struct ResolvedLinkChain {
    /// Ordered outer -> inner.
    pub levels: Vec<LinkChainLevel>,
    /// The deepest mapping reached: the innermost mount crossed, or the base the walk started from
    /// where it crossed none.
    pub innermost: NodeMapping,
    /// The innermost repository's committed state. Carries registry entries that
    /// the staged state has already dropped, such as a link staged for removal.
    pub innermost_current_state: Arc<State>,
    /// What the walk did not consume, named from `innermost`. The path asked for where no
    /// link was crossed, and what stands below the innermost mount where one was.
    pub remainder_path: RelativePathBuf,
    /// The node the whole path names in `innermost.state`, `None` where one of its names doesn't
    /// resolve. For an empty path, the node of the base the walk started from: its root, or the
    /// node its link exposes for a base below a link mount.
    pub node: Option<NodeID>,
}

/// Resolve `remainder_path`, which names a path below `base`, down through any
/// link boundaries into the crossed links, the innermost mapping and what is left
/// unconsumed there. Like `State::locate_node_below` but records each crossed link.
/// Bounded by `MAX_LINK_DEPTH` and the repositories visited ([`link_loop`]).
///
/// Both ends take the same shape: a mapping plus the remainder below it is the path in the
/// repository instance's file system throughout, so a walk starting below the repository root
/// answers with the same paths one starting at it does.
///
/// `ancestors` names the repositories a walk that reached `base` through links already passed
/// through, the outermost first and `base`'s own last, and for a walk from the outermost repository
/// is that repository's own alone, or empty. The links between them count toward `MAX_LINK_DEPTH`
/// and the visited repositories as the links this walk crosses do, so the walk answers as one from
/// the outermost repository would. The list of visited repositories is built at the first link the
/// walk meets, so a path that crosses none allocates nothing for it.
///
/// Not an `async fn`: it returns the walk's future itself, which holds its arguments once.
pub fn resolve_link_chain(
    base: NodeMapping,
    state_current: Arc<State>,
    remainder_path: RelativePath,
    parent_branch: BranchId,
    ancestors: &[RepositoryId],
) -> impl Future<Output = Result<ResolvedLinkChain, LinkError>> {
    resolve_link_chain_in(
        base,
        state_current,
        remainder_path,
        parent_branch,
        None,
        ancestors,
    )
}

/// [`resolve_link_chain`] for a walk that stages through `tracker`: every link crossed is tracked,
/// and each level reaches the state the tracker shares for its repository
/// ([`LinkTracker::track`]), so the walk folds the change up through every intermediate link.
/// Not an `async fn`, as [`resolve_link_chain`] isn't.
pub fn resolve_tracked_link_chain(
    base: NodeMapping,
    state_current: Arc<State>,
    remainder_path: RelativePath,
    tracker: &LinkTracker,
) -> impl Future<Output = Result<ResolvedLinkChain, LinkError>> {
    resolve_link_chain_in(
        base,
        state_current,
        remainder_path,
        BranchId::default(),
        Some(tracker),
        &[],
    )
}

/// Why a walk of a path doesn't go below a link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkLoop {
    /// The walk has already crossed [`state::MAX_LINK_DEPTH`] links.
    TooDeep,
    /// The walk has already passed through the link's repository.
    Cyclic,
}

/// Why a walk of a path that has passed through the repositories `passed`, the outermost first and
/// the one that holds the link last, doesn't go below a link to `linked`, and `None` where it does.
pub fn link_loop(passed: &[RepositoryId], linked: RepositoryId) -> Option<LinkLoop> {
    if passed.len() > state::MAX_LINK_DEPTH {
        Some(LinkLoop::TooDeep)
    } else if passed.contains(&linked) {
        Some(LinkLoop::Cyclic)
    } else {
        None
    }
}

async fn resolve_link_chain_in(
    base: NodeMapping,
    state_current: Arc<State>,
    mut remainder_path: RelativePath,
    parent_branch: BranchId,
    tracker: Option<&LinkTracker>,
    ancestors: &[RepositoryId],
) -> Result<ResolvedLinkChain, LinkError> {
    let mut levels: Vec<LinkChainLevel> = Vec::new();
    let mut passed: Vec<RepositoryId> = Vec::new();

    let mut cur_repository = base.repository;
    let mut cur_state = base.state;
    let mut cur_current_state = state_current;
    let mut cur_branch = parent_branch;
    let mut cur_node = base.node;
    let mut base_node = base.node;
    let mut mount_path = base.path.into_buf();
    let mut below_mount = RelativePathBuf::new();

    let resolved = loop {
        if remainder_path.is_empty() {
            break Some(cur_node);
        }
        let name = remainder_path.pop_root();
        if is_reserved_node_name(name) {
            return Err(InvalidPath {
                path: name.to_string(),
            }
            .into());
        }
        let name_hash = crate::hash::hash_string(name);
        below_mount.push(name);

        // A segment that does not resolve is the boundary of what exists: the
        // current level is innermost and the rest is the target to create. This
        // is the `link add` case, whose target does not exist yet.
        match cur_state
            .find_subnode(cur_repository.clone(), cur_node, name_hash)
            .await
        {
            Ok(node_id) => cur_node = node_id,
            Err(error) if error.is_node_not_found() => {
                while !remainder_path.is_empty() {
                    below_mount.push(remainder_path.pop_root());
                }
                break None;
            }
            Err(error) => {
                return Err(error).forward::<LinkError>("Failed to look up a name of the path");
            }
        }

        if remainder_path.is_empty() {
            break Some(cur_node);
        }

        let node = cur_state
            .node(cur_repository.clone(), cur_node)
            .await
            .forward::<LinkError>("Invalid path")?;

        if node.is_link() {
            let link = node.linked_node();
            let child_repository_id = link.repository;

            if levels.is_empty() {
                passed.extend_from_slice(ancestors);
                if ancestors.is_empty() {
                    passed.push(cur_repository.id);
                }
            }
            if let Some(looping) = link_loop(&passed, child_repository_id) {
                return Err(LinkError::internal(match looping {
                    LinkLoop::TooDeep => "Maximum link nesting depth exceeded",
                    LinkLoop::Cyclic => "Cyclic link nesting detected",
                }));
            }
            passed.push(child_repository_id);

            let link_reference = cur_state
                .link_find(cur_repository.clone(), child_repository_id, cur_node)
                .await
                .forward::<LinkError>("Failed to find link")?;
            let resolved_branch = link_reference.resolve_branch(cur_branch);

            // Committed pin, or the staged pin for a freshly added link.
            let old_signature = match cur_current_state
                .link_find(cur_repository.clone(), child_repository_id, cur_node)
                .await
            {
                Ok(reference) => reference.signature,
                Err(_) => link_reference.signature,
            };

            let child_repository = cur_repository.to_link_context(child_repository_id).await;
            let child_state = if let Some(tracker) = tracker {
                tracker
                    .track(
                        (&cur_repository, &cur_state),
                        cur_node,
                        child_repository_id,
                        link.revision,
                    )
                    .await
            } else {
                State::deserialize(child_repository.clone(), link.revision).await
            }
            .forward::<LinkError>("Failed deserializing state")?;
            let child_current_state = State::deserialize(child_repository.clone(), old_signature)
                .await
                .forward::<LinkError>("Failed deserializing state")?;

            mount_path.push(below_mount.as_str());
            levels.push(LinkChainLevel {
                repository: cur_repository.clone(),
                state: cur_state.clone(),
                link_node_id: cur_node,
                child_repository_id,
                branch: resolved_branch,
                stored_branch: link_reference.branch_to_store(resolved_branch, cur_branch),
                old_signature,
                mount: mount_path.clone().freeze(),
                child_node: link.node,
                current_child: child_current_state.clone(),
                auto_follows: link_reference.auto_follows(),
            });

            cur_repository = child_repository;
            cur_state = child_state;
            cur_current_state = child_current_state;
            cur_branch = resolved_branch;
            cur_node = link.node;
            base_node = link.node;
            below_mount.clear();
        }
    };

    Ok(ResolvedLinkChain {
        levels,
        innermost: NodeMapping {
            repository: cur_repository,
            state: cur_state,
            path: mount_path.freeze(),
            node: base_node,
        },
        innermost_current_state: cur_current_state,
        remainder_path: below_mount,
        node: resolved,
    })
}

impl ResolvedLinkChain {
    /// The branch of the repository holding the innermost link, under a top level on
    /// `parent_branch`.
    pub fn owner_branch(&self, parent_branch: BranchId) -> BranchId {
        self.levels
            .last()
            .map_or(parent_branch, |level| level.branch)
    }

    /// The repository and state of each level, outer -> inner, ending with `innermost`'s.
    pub fn holders(&self) -> impl Iterator<Item = (&Arc<RepositoryContext>, &Arc<State>)> {
        self.levels
            .iter()
            .map(|level| (&level.repository, &level.state))
            .chain([(&self.innermost.repository, &self.innermost.state)])
    }

    /// Where the working tree shows `innermost`'s repository: the root where no link was crossed,
    /// else each mount of it, at the pin crossed, by the repository holding the innermost link
    /// crossed.
    pub(crate) async fn innermost_mounts(&self) -> Result<Vec<Mount>, StateError> {
        let Some((level, above)) = self.levels.split_last() else {
            return Ok(vec![Mount::root()]);
        };
        let (repository, state) = (&level.repository, &level.state);
        let holder_mount = match above.last() {
            Some(above) => {
                let node = above
                    .state
                    .node(above.repository.clone(), above.link_node_id)
                    .await?;
                Mount::of_link(repository, state, node.child, above.mount.clone()).await?
            }
            None => Mount::root(),
        };
        let pin = state
            .node(repository.clone(), level.link_node_id)
            .await?
            .address
            .hash;
        let mut mounts = Vec::new();
        for row in state.link_list(repository.clone()).await? {
            if row.repository != level.child_repository_id {
                continue;
            }
            let (path, node) = tokio::try_join!(
                state.node_path(repository.clone(), row.local_node),
                state.node(repository.clone(), row.local_node),
            )?;
            if node.address.hash != pin {
                continue;
            }
            if let Some(path) = holder_mount.spell_str(&path) {
                mounts.push(
                    Mount::of_link(
                        &self.innermost.repository,
                        &self.innermost.state,
                        node.child,
                        path,
                    )
                    .await?,
                );
            }
        }
        Ok(mounts)
    }

    /// The repositories of [`Self::holders`].
    pub fn holder_ids(&self) -> Vec<RepositoryId> {
        self.holders().map(|(holder, _)| holder.id).collect()
    }

    /// How a pin change staged in `innermost` realizes: in the working tree where `innermost` is
    /// the instance's repository, and otherwise with the outermost link's pin change
    /// ([`propagate_link_chain`]).
    pub fn innermost_realize(&self) -> LinkPinRealize {
        if self.levels.is_empty() {
            LinkPinRealize::WorkingTree
        } else {
            LinkPinRealize::StateOnly
        }
    }

    /// The link `remainder_path` names below `innermost`, with its node ID there. `link_path` is
    /// the path the chain was resolved from, which an error names.
    pub async fn innermost_link(
        &self,
        link_path: &RelativePath,
    ) -> Result<(NodeID, Node), LinkError> {
        let NodeMapping {
            repository, state, ..
        } = &self.innermost;
        let node_id = state
            .locate_node_below(
                repository.clone(),
                self.innermost.node,
                self.remainder_path.as_str(),
            )
            .await
            .and_then(FoundNode::into_own_node)
            .forward::<LinkError>("Invalid path")?;
        if !node_id.is_valid_node_id() {
            return Err(InvalidPath {
                path: link_path.to_string(),
            }
            .into());
        }
        let link_node = state
            .node(repository.clone(), node_id)
            .await
            .forward::<LinkError>("Failed deserializing state")?;
        if !link_node.is_link() {
            return Err(NotALink {
                path: link_path.to_string(),
            }
            .into());
        }
        Ok((node_id, link_node))
    }

    /// The stale row ([`is_stale_row`]) of the link registry of `innermost` whose local node stands
    /// at `remainder_path`, `None` where it holds none.
    pub async fn stale_row(&self) -> Result<Option<LinkReference>, LinkError> {
        let NodeMapping {
            repository, state, ..
        } = &self.innermost;
        let rows = state
            .link_list(repository.clone())
            .await
            .forward::<LinkError>("Failed to list links")?;
        for row in rows {
            let Ok(node) = state.node(repository.clone(), row.local_node).await else {
                continue;
            };
            if is_stale_row(&row, &node)
                && state
                    .node_path_below(repository.clone(), row.local_node, self.innermost.node)
                    .await
                    .is_ok_and(|path| {
                        path.is_some_and(|path| {
                            fold_eq(path.as_str(), self.remainder_path.as_str())
                        })
                    })
            {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    /// The stale row ([`Self::stale_row`]) at `remainder_path`, unless `found`, the lookup of
    /// [`Self::innermost_link`] there, found a link node not staged for deletion.
    pub async fn stale_row_unless_live(
        &self,
        found: &Result<(NodeID, Node), LinkError>,
    ) -> Result<Option<LinkReference>, LinkError> {
        if found
            .as_ref()
            .is_ok_and(|(_, node)| !node.is_staged_delete())
        {
            return Ok(None);
        }
        self.stale_row().await
    }

    /// The child (state, repository) mounted by level `index`: the next level's
    /// parent for an intermediate level, or `innermost`'s for the last level.
    /// Used by the inner -> outer folding passes.
    pub fn child_at(&self, index: usize) -> (Arc<State>, Arc<RepositoryContext>) {
        if index + 1 < self.levels.len() {
            (
                self.levels[index + 1].state.clone(),
                self.levels[index + 1].repository.clone(),
            )
        } else {
            (
                self.innermost.state.clone(),
                self.innermost.repository.clone(),
            )
        }
    }
}

/// Whether `row`, a row of a link registry, names no live link node: `node`, its local node, is not
/// a link node mounting the repository the row names, or is discarded or staged for deletion.
pub fn is_stale_row(row: &LinkReference, node: &Node) -> bool {
    !node.is_link()
        || node.is_discarded()
        || node.is_staged_delete()
        || RepositoryId::from(node.address.context) != row.repository
}

/// Warns that the link registry holds a stale row ([`is_stale_row`]) at `path`, and how to repair it.
pub(crate) fn warn_stale_row(path: &str) {
    crate::lore_warn!(
        "{path}: the link registry still records a link the tree no longer holds at this path; \
         run `lore link remove {path}`, then `lore link add` with `--pin` to mount it again"
    );
}

/// Warns that the link registry holds a stale row ([`is_stale_row`]) of `repository` at
/// `local_node`, a node whose path can't be read.
pub(crate) fn warn_stale_row_without_path(repository: RepositoryId, local_node: NodeID) {
    crate::lore_warn!(
        "The link registry still records a link to repository {repository} at node {local_node}, \
         which the tree no longer holds at any path"
    );
}

/// Reserialize each linked state inner -> outer and fold its new signature into
/// its parent's link node and registry, so a change made in the innermost repo
/// is captured transitively by the top-level staged anchor.
///
/// Each state stages first the moves its staged climbs promoted ([`drain_promoted_moves`]), the
/// top-level one included. The caller is responsible for serializing + anchoring the top-level
/// state afterwards.
///
/// `realize` applies to the outermost link's pin, whose change realizes the whole chain's at the
/// link's path in the repository the chain starts from, which is the working tree's path for a
/// chain resolved from the instance's root.
pub async fn propagate_link_chain(
    chain: &ResolvedLinkChain,
    token: &RepositoryWriteToken,
    realize: LinkPinRealize,
) -> Result<(), LinkError> {
    propagate_link_levels(chain, chain.levels.len(), token, realize).await
}

/// [`propagate_link_chain`] through the outermost `levels` of `chain` alone, where the levels
/// below them already pin what they should.
pub async fn propagate_link_levels(
    chain: &ResolvedLinkChain,
    levels: usize,
    token: &RepositoryWriteToken,
    realize: LinkPinRealize,
) -> Result<(), LinkError> {
    // Inner -> outer: serialize each child before repinning its parent.
    for i in (0..levels).rev() {
        let level = &chain.levels[i];
        let (child_state, child_repository) = chain.child_at(i);

        child_state.reparent_onto(level.old_signature);
        drain_promoted_moves(&child_repository, &child_state).await?;
        let new_signature = child_state
            .serialize(child_repository.clone(), token)
            .await
            .forward::<LinkError>("Failed to serialize linked state")?;

        if i == 0 && matches!(realize, LinkPinRealize::WorkingTree) {
            Box::pin(stage_level_pin(
                level,
                &child_repository,
                token,
                new_signature,
            ))
            .await?;
            continue;
        }
        repin_link_node(
            &level.state,
            level.repository.clone(),
            level.child_repository_id,
            level.stored_branch,
            new_signature,
            level.link_node_id,
            NodeFlags::Staged,
        )
        .await
        .forward::<LinkError>("Failed to update link pin")?;
    }
    let (top_repository, top_state) = match chain.levels.first() {
        Some(level) => (&level.repository, &level.state),
        None => (&chain.innermost.repository, &chain.innermost.state),
    };
    drain_promoted_moves(top_repository, top_state).await
}

/// Stages `new_signature` as the pin of `level`'s link in the instance's own repository.
/// It uses `token`, that repository's write token, to realize the change at the link's mount.
/// The caller boxes it and takes it only for a merge or its abort.
async fn stage_level_pin(
    level: &LinkChainLevel,
    child_repository: &Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    new_signature: Hash,
) -> Result<(), LinkError> {
    let repository = &level.repository;
    let (path, link_node, reference) = tokio::try_join!(
        level
            .state
            .node_path_below(repository.clone(), level.link_node_id, ROOT_NODE),
        level.state.node(repository.clone(), level.link_node_id),
        level.state.link_find(
            repository.clone(),
            level.child_repository_id,
            level.link_node_id
        ),
    )
    .forward::<LinkError>("Failed reading the link")?;
    let path = path.ok_or_else(|| LinkError::internal("Failed reading the link"))?;
    stage_link_pin(
        repository.clone(),
        &level.state,
        child_repository,
        path,
        link_node,
        reference.signature,
        new_signature,
        level.stored_branch,
        LinkMountSource::SamePath,
        LinkPinWrite::WorkingTree(token),
    )
    .await
    .map(drop)
}

/// Stages each whole move a staged climb in `state` promoted, a link's repin or its add among
/// them, as staging inside the directory does
/// ([`crate::file::stage::stage_queued_promoted_moves`]).
async fn drain_promoted_moves(
    repository: &Arc<RepositoryContext>,
    state: &State,
) -> Result<(), LinkError> {
    crate::file::stage::stage_queued_promoted_moves(repository, state)
        .await
        .forward::<LinkError>("Failed to stage the move of a directory holding a link")
}

/// The mounts of one repository in one parent, which share its state, as [`settle_mounts`]
/// settled them.
struct SettledMounts {
    parent_repository: Arc<RepositoryContext>,
    parent_state: Arc<State>,
    parent_repository_id: RepositoryId,
    linked: LinkedState,
    content: LinkedStagedContent,
    /// The walked mounts holding a change.
    holding: Vec<NodeID>,
    /// The walked mounts and the mounts the settle moved, sorted.
    settled: Vec<NodeID>,
}

/// Settles the links a stage changed ([`drained_contexts`], [`settle_mounts`]), marking the walked
/// mounts holding a change staged.
pub async fn drain_link_tracker(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    state: Arc<State>,
    link_tracker: &LinkTracker,
) -> Result<(), StateError> {
    let Some((contexts, all_contexts)) = drained_contexts(&repository, link_tracker) else {
        return Ok(());
    };
    for mounts in group_mounts(&contexts) {
        let settled = settle_mounts((&repository, &state), &all_contexts, &mounts, token).await?;
        for link_node in settled.holding {
            settled
                .parent_state
                .node_mark(
                    &settled.parent_repository,
                    link_node,
                    Mark::staged(NodeFlags::Staged, true),
                )
                .await?;
        }
    }
    Ok(())
}

/// Settles the links an unstage or a reset changed ([`drained_contexts`], [`settle_mounts`]),
/// unstaging each mount left as `state_current`, the current revision, holds it, with nothing
/// staged below it ([`unstages_settled_mount`]).
pub async fn drain_link_tracker_unstaging(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    state: Arc<State>,
    link_tracker: &LinkTracker,
    state_current: &Arc<State>,
) -> Result<(), StateError> {
    let Some((contexts, all_contexts)) = drained_contexts(&repository, link_tracker) else {
        return Ok(());
    };
    // Read once a state settles holding nothing staged, which alone leaves a mount to unstage.
    let committed = tokio::sync::OnceCell::new();
    for mounts in group_mounts(&contexts) {
        let settled = settle_mounts((&repository, &state), &all_contexts, &mounts, token).await?;
        if settled.content == LinkedStagedContent::Staged {
            continue;
        }
        let committed = committed
            .get_or_try_init(|| committed_links(&repository, state_current, contexts.iter().rev()))
            .await?;
        let (parent_repository, parent_state) = (&settled.parent_repository, &settled.parent_state);
        for &link_node in &settled.settled {
            let Some(committed) = committed.get(&(settled.parent_repository_id, link_node)) else {
                continue;
            };
            if unstages_settled_mount(
                (parent_repository, parent_state),
                link_node,
                &settled.linked,
                committed,
            )
            .await?
            {
                parent_state
                    .node_clear(parent_repository, link_node, Clear::Staged)
                    .await?;
                let parent = parent_state
                    .node(parent_repository.clone(), link_node)
                    .await?
                    .parent;
                state::clear_propagation(
                    parent_state,
                    parent_repository,
                    parent,
                    NodeFlags::Staged.bits(),
                )
                .await?;
            }
        }
    }
    Ok(())
}

/// The links to settle after a `stage`, `unstage` or `reset` walk, innermost first: every link the
/// walk modified, and every tracked link around one (if C changed, B must settle so A's pin
/// updates), each with every mount of it, which share its state; with every link tracked. `None`
/// where the walk modified none.
fn drained_contexts(
    repository: &RepositoryContext,
    link_tracker: &LinkTracker,
) -> Option<(Vec<LinkContext>, Vec<LinkContext>)> {
    if !link_tracker.has_modifications() {
        return None;
    }

    let all_contexts = link_tracker.all_links();

    let mut contexts: Vec<LinkContext> = link_tracker.get_links_needing_rehash();
    let mut i = 0;
    while i < contexts.len() {
        let parent_repo_id = contexts[i].parent_repository_id;
        if parent_repo_id != repository.id {
            for parent_ctx in all_contexts
                .iter()
                .filter(|other| other.link_repository_id == parent_repo_id)
            {
                if !contexts.contains(parent_ctx) {
                    contexts.push(parent_ctx.clone());
                }
            }
        }
        i += 1;
    }

    // Depth is the length of the ancestor chain, following `parent_repository_id` up to the
    // top-level repo.
    let depth_of = |ctx: &LinkContext| -> usize {
        let mut depth = 0usize;
        let mut parent_id = ctx.parent_repository_id;
        // Bounded by the number of tracked links; also guards against a cycle.
        while parent_id != repository.id && depth <= all_contexts.len() {
            let Some(parent) = all_contexts
                .iter()
                .find(|other| other.link_repository_id == parent_id)
            else {
                break;
            };
            depth += 1;
            parent_id = parent.parent_repository_id;
        }
        depth
    };
    // Descending depth: deepest-nested links reserialize before the parents whose pins fold them in.
    contexts.sort_by_key(|ctx| std::cmp::Reverse(depth_of(ctx)));
    Some((contexts, all_contexts))
}

/// `contexts` grouped by the mounts of one repository in one parent, which share its state.
fn group_mounts(contexts: &[LinkContext]) -> impl Iterator<Item = Vec<&LinkContext>> {
    group_by(contexts, |ctx| {
        (
            ctx.parent_repository_id,
            ctx.link_repository_id,
            Arc::as_ptr(&ctx.link_state) as usize,
        )
    })
    .into_iter()
    .map(|(_, mounts)| mounts)
}

/// Settles `mounts`, the mounts of one repository in one parent, which share its state, once
/// ([`settle_linked_staged_state`]) at each mount [`sharing_mounts`] selects: a state holding
/// nothing staged or dirty puts them back at the revision it is built on. The parent is `state`,
/// a state of `repository`, or the tracked state of the link of `all_contexts` mounting it.
async fn settle_mounts(
    (repository, state): (&Arc<RepositoryContext>, &Arc<State>),
    all_contexts: &[LinkContext],
    mounts: &[&LinkContext],
    token: &RepositoryWriteToken,
) -> Result<SettledMounts, StateError> {
    let link_context = mounts[0];
    // The parent state holding this link's pin: the top-level state, or the
    // tracked child state of the context mounting this one's parent.
    let (parent_state, parent_repository) = if link_context.parent_repository_id == repository.id {
        (state.clone(), repository.clone())
    } else if let Some(parent_ctx) = all_contexts
        .iter()
        .find(|other| other.link_repository_id == link_context.parent_repository_id)
    {
        let parent_repository = repository
            .to_link_context(parent_ctx.link_repository_id)
            .await;
        (parent_ctx.link_state.clone(), parent_repository)
    } else {
        (state.clone(), repository.clone())
    };

    let staged_ref = parent_state
        .link_find(
            parent_repository.clone(),
            link_context.link_repository_id,
            link_context.link_node_id,
        )
        .await?;

    let linked_state = &link_context.link_state;
    lore_debug!(
        "Setting link parent to {}",
        linked_state.committed_revision()
    );

    let linked_repository = parent_repository
        .to_link_context(link_context.link_repository_id)
        .await;
    let walked: Vec<NodeID> = mounts.iter().map(|ctx| ctx.link_node_id).collect();
    let holding = mounts_holding_changes(
        (&parent_repository, &parent_state),
        (&linked_repository, linked_state),
        &walked,
    )
    .await?;
    let linked = (linked_repository, linked_state.clone());
    let content = LinkedStagedContent::of(linked_state, &linked.0).await;
    let moved = settle_linked_staged_state(
        &parent_state,
        parent_repository.clone(),
        sharing_mounts(linked_state, &holding),
        staged_ref.branch,
        &linked,
        content,
        token,
    )
    .await?;

    lore_debug!(
        "Updating link nodes {moved:?} of repository {}: old_hash={}",
        link_context.link_repository_id,
        staged_ref.signature,
    );

    let mut settled = walked;
    settled.extend(moved);
    settled.sort_unstable();
    settled.dedup();
    Ok(SettledMounts {
        parent_repository,
        parent_state,
        parent_repository_id: link_context.parent_repository_id,
        linked,
        content,
        holding,
        settled,
    })
}

/// The row and node `state_current`, the current revision, holds for each link of `contexts`,
/// outermost first, keyed by the holding repository and the node; a nested link's are read from
/// the committed pin of the link around it.
async fn committed_links<'a>(
    repository: &Arc<RepositoryContext>,
    state_current: &Arc<State>,
    contexts: impl Iterator<Item = &'a LinkContext> + Clone,
) -> Result<HashMap<(RepositoryId, NodeID), (LinkReference, Node)>, StateError> {
    let mut holders: HashMap<RepositoryId, LinkedState> = HashMap::new();
    holders.insert(repository.id, (repository.clone(), state_current.clone()));
    let mut committed = HashMap::new();
    for context in contexts.clone() {
        let Some((holder, holder_state)) = holders.get(&context.parent_repository_id).cloned()
        else {
            continue;
        };
        let Some(row) = holder_state
            .link_find_if_present(
                holder.clone(),
                context.link_repository_id,
                context.link_node_id,
            )
            .await?
        else {
            continue;
        };
        let node = holder_state
            .node(holder.clone(), context.link_node_id)
            .await?;
        let holds_links = contexts
            .clone()
            .any(|other| other.parent_repository_id == context.link_repository_id);
        if let std::collections::hash_map::Entry::Vacant(entry) =
            holders.entry(context.link_repository_id)
            && holds_links
        {
            let linked = holder.to_link_context(context.link_repository_id).await;
            let linked_state = State::deserialize(linked.clone(), row.signature).await?;
            entry.insert((linked, linked_state));
        }
        committed.insert(
            (context.parent_repository_id, context.link_node_id),
            (row, node),
        );
    }
    Ok(committed)
}

/// Whether the mount `link_node`, settled at `linked`, is back as `committed`, the current
/// revision's row and node, holds nothing staged, and so is staged for nothing.
async fn unstages_settled_mount(
    (parent_repository, parent_state): (&Arc<RepositoryContext>, &State),
    link_node: NodeID,
    (linked_repository, linked_state): &LinkedState,
    (committed_row, committed_node): &(LinkReference, Node),
) -> Result<bool, StateError> {
    let node = parent_state
        .node(parent_repository.clone(), link_node)
        .await?;
    if !node.is_staged()
        || node.staged_action() != LoreNodeStagedAction::None
        || node.is_staged_merge()
        || node.child != committed_node.child
        || linked_state.committed_revision() != committed_row.signature
        || linked_state.is_merge_or_cherry_pick_or_revert()
    {
        return Ok(false);
    }
    let row = parent_state
        .link_find(
            parent_repository.clone(),
            committed_row.repository,
            link_node,
        )
        .await?;
    if (row.branch, row.flags) != (committed_row.branch, committed_row.flags) {
        return Ok(false);
    }
    Ok(!linked_state
        .node_has_staged_children(linked_repository.clone(), node.child)
        .await?)
}

/// Force-realizes specific file paths from a linked repository state at the
/// mount path, regardless of any state-to-state diff.
///
/// Restore on-disk content from `link_state` for those of `paths` (mount-relative) the view
/// keeps, and unlink any `~mine`/`~theirs`/`~base` sidecars at the same paths.
///
/// Used during merge abort to clean up filesystem-only artifacts: marker
/// bytes inside conflicted file contents and sidecar files. The
/// state-to-state diff from `realize_link_pin_change` doesn't touch these
/// (sidecars aren't in any state, and marker bytes inside a file are not
/// produced by `realize_changes` — they're produced by `realize_conflicts`).
///
/// `link_path` is the link's mount path in the parent repository, and `mounted` the node of
/// `link_state` mounted there. `paths` are below the mount.
pub async fn restore_link_paths_from_state(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    link_context: Arc<RepositoryContext>,
    link_path: RelativePath,
    link_state: Arc<State>,
    mounted: NodeID,
    paths: &[RelativePath],
) -> Result<(), LinkError> {
    if paths.is_empty() {
        return Ok(());
    }

    with_write_operation(&repository, token, async |operation| {
        for link_relative in paths {
            let mount_path = link_path.join(link_relative.as_str());
            sync::unlink_merge_artifacts(&operation, &mount_path).await;
            if repository
                .filter
                .excludes(&mount_path, false, FilterMode::View)
            {
                continue;
            }

            let Some(node_id) = link_state
                .locate_node_below(link_context.clone(), mounted, link_relative.as_str())
                .await
                .forward::<LinkError>("Failed resolving link node")?
                .own_node()
            else {
                continue;
            };
            let block = link_state
                .block(link_context.clone(), NodeBlock::index(node_id))
                .await
                .forward::<LinkError>("Failed deserializing state node block")?;
            let node = block.node(Node::index(node_id));
            if !node.is_file() {
                continue;
            }
            crate::fs::realize::realize_file(
                link_context.clone(),
                operation.clone(),
                mount_path,
                node,
                Arc::default(),
            )
            .await
            .forward::<LinkError>("Failed synchronizing link changes")?;
        }

        Ok(())
    })
    .await
}

/// The links of `state`'s registry, each with whether the merge in progress in `state` merged it.
pub(crate) async fn links_and_merged(
    state: &State,
    repository: Arc<RepositoryContext>,
) -> Result<Vec<(LinkReference, bool)>, LinkError> {
    let (entries, links) = tokio::try_join!(
        state.deserialize_link_merge_state(repository.clone()),
        state.link_list(repository),
    )
    .forward::<LinkError>("Failed to read the links of the merge")?;
    Ok(links
        .into_iter()
        .map(|link| {
            let merged = entries
                .iter()
                .any(|entry| !entry.is_conflict() && entry.local_node == link.local_node);
            (link, merged)
        })
        .collect())
}

/// The node of `link`, a link row of `state`, with its path, or `None` where the node is not staged.
pub(crate) async fn staged_link_node(
    state: &State,
    repository: &Arc<RepositoryContext>,
    link: &LinkReference,
) -> Result<Option<(Node, String)>, StateError> {
    let node = state.node(repository.clone(), link.local_node).await?;
    if !node.is_staged() {
        return Ok(None);
    }
    let path = state.node_path(repository.clone(), link.local_node).await?;
    Ok(Some((node, path)))
}

/// Returns the path of every staged link node (add, delete, or update) across both states' link
/// registries, with the repository it links. It checks for a cancel before each row of the
/// registries it reads.
pub async fn list_staged_node_paths(
    state_current: &Arc<State>,
    state_staged: &Arc<State>,
    repository: Arc<RepositoryContext>,
) -> Result<Vec<(RelativePath, RepositoryId)>, LinkError> {
    let staged_links = state_staged
        .link_list(repository.clone())
        .await
        .forward::<LinkError>("Failed to list staged links")?;
    let current_links = state_current
        .link_list(repository.clone())
        .await
        .forward::<LinkError>("Failed to list current links")?;

    let mut seen: std::collections::HashSet<NodeID> = std::collections::HashSet::new();
    let mut paths = Vec::new();

    for link_reference in staged_links.iter().chain(current_links.iter()) {
        check_cancelled()?;
        if !seen.insert(link_reference.local_node) {
            continue;
        }
        let Ok(Some((_, path))) = staged_link_node(state_staged, &repository, link_reference).await
        else {
            continue;
        };
        let Ok(path) = RelativePath::from_str(&path);
        paths.push((path, link_reference.repository));
    }
    Ok(paths)
}

#[derive(Debug, Clone)]
pub struct LinkPinChange {
    pub link_path: String,
    pub link_repository: RepositoryId,
    pub revision_from: Hash,
    pub revision_to: Hash,
    pub tracking_from: bool,
    pub tracking_to: bool,
}

/// A link in a revision's registry, with its path and the node it mounts.
pub struct LinkAtPath {
    pub path: String,
    pub reference: LinkReference,
    pub mount_source: Option<NodeID>,
}

impl LinkAtPath {
    /// Whether `other` is the same link: at the same path, of the same repository, branch, pin
    /// and flags, and mounting the same node.
    pub fn same_link(&self, other: &LinkAtPath) -> bool {
        self.path == other.path
            && self.reference.repository() == other.reference.repository()
            && self.reference.branch() == other.reference.branch()
            && self.reference.signature() == other.reference.signature()
            && self.reference.flags() == other.reference.flags()
            && self.mount_source == other.mount_source
    }
}

/// Each link in `state`'s registry whose local node has a readable path, stale rows
/// ([`is_stale_row`]) included. A path read the store slows down, or a cancellation, fails it.
pub async fn link_pins_by_path(
    state: &Arc<State>,
    repository: Arc<RepositoryContext>,
) -> Result<Vec<LinkAtPath>, LinkError> {
    let links = state
        .link_list(repository.clone())
        .await
        .forward::<LinkError>("Failed to list links")?;
    links_at_paths(state, repository, &links).await
}

/// [`link_pins_by_path`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub extern "C" fn link_pins_by_path_stacked_in_debug<'a>(
    state: &'a Arc<State>,
    repository: Arc<RepositoryContext>,
) -> impl Future<Output = Result<Vec<LinkAtPath>, LinkError>> + Send + 'a {
    link_pins_by_path(state, repository)
}

/// A function of its own so its loop's locals, which cross two awaits, are not
/// reserved while [`link_pins_by_path`] reads the registry.
async fn links_at_paths(
    state: &Arc<State>,
    repository: Arc<RepositoryContext>,
    links: &[LinkReference],
) -> Result<Vec<LinkAtPath>, LinkError> {
    let mut pins = Vec::with_capacity(links.len());
    for link_reference in links {
        let path = match state
            .node_path(repository.clone(), link_reference.local_node())
            .await
        {
            Ok(path) => path,
            Err(err) if err.is_slow_down_or_cancelled() => {
                return Err(err).forward::<LinkError>("Failed to read the path of a link");
            }
            Err(err) => {
                lore_debug!(
                    "Skipping link registry entry for node {} with no resolvable path: {err}",
                    link_reference.local_node(),
                );
                continue;
            }
        };
        let mount_source = state
            .node(repository.clone(), link_reference.local_node())
            .await
            .forward::<LinkError>("Failed to read link node")?
            .mount_source();
        pins.push(LinkAtPath {
            path,
            reference: *link_reference,
            mount_source,
        });
    }
    Ok(pins)
}

/// The links present in both revisions at one path that move only their branch, which leaves their
/// link node as it is. A walk under [`crate::state::DiffFlags::NotesLinkNodes`] reports every other
/// change of a link on its link node.
///
/// Links are matched by path, not node id: node ids are not stable across
/// revisions.
pub async fn diff_link_branches(
    repository: Arc<RepositoryContext>,
    state_from: &Arc<State>,
    state_to: &Arc<State>,
) -> Result<Vec<LinkPinChange>, LinkError> {
    let (from_pins, to_pins) = pins_of_both(repository, state_from, state_to).await?;
    Ok(link_branch_changes(&from_pins, &to_pins))
}

/// Whether a link of `state_from`'s registry differs from `state_to`'s, per
/// [`touched_link_repositories`].
pub async fn link_registries_differ(
    repository: Arc<RepositoryContext>,
    state_from: &Arc<State>,
    state_to: &Arc<State>,
) -> Result<bool, LinkError> {
    let (from_pins, to_pins) = pins_of_both(repository, state_from, state_to).await?;
    Ok(touched_link_repositories(&from_pins, &to_pins)
        .next()
        .is_some())
}

/// Whether a link of `state_from`'s registry moves its pin, branch or flags in `state_to`, per
/// [`link_repinned`].
pub async fn links_repinned(
    repository: Arc<RepositoryContext>,
    state_from: &Arc<State>,
    state_to: &Arc<State>,
) -> Result<bool, LinkError> {
    let (from_pins, to_pins) = pins_of_both(repository, state_from, state_to).await?;
    let from_by_path: HashMap<&str, &LinkAtPath> = from_pins
        .iter()
        .map(|from| (from.path.as_str(), from))
        .collect();
    Ok(to_pins.iter().any(|to| {
        from_by_path
            .get(to.path.as_str())
            .is_some_and(|from| link_repinned(from, to))
    }))
}

/// [`links_repinned`] for cross-crate use on a per-request path.
#[lore_macro::stacked_in_debug]
pub extern "C" fn links_repinned_stacked_in_debug<'a>(
    repository: Arc<RepositoryContext>,
    state_from: &'a Arc<State>,
    state_to: &'a Arc<State>,
) -> impl Future<Output = Result<bool, LinkError>> + Send + 'a {
    links_repinned(repository, state_from, state_to)
}

/// Whether `to` holds the link `from` holds, at its path and of its repository, at another pin,
/// branch or flags. The mount is not compared: its node ids differ between pins.
pub fn link_repinned(from: &LinkAtPath, to: &LinkAtPath) -> bool {
    let (from_row, to_row) = (&from.reference, &to.reference);
    from.path == to.path
        && from_row.repository() == to_row.repository()
        && (from_row.signature() != to_row.signature()
            || from_row.branch() != to_row.branch()
            || from_row.flags() != to_row.flags())
}

/// The links of `state_from` and of `state_to` at their paths ([`link_pins_by_path`]), read
/// side by side.
async fn pins_of_both(
    repository: Arc<RepositoryContext>,
    state_from: &Arc<State>,
    state_to: &Arc<State>,
) -> Result<(Vec<LinkAtPath>, Vec<LinkAtPath>), LinkError> {
    tokio::try_join!(
        link_pins_by_path(state_from, repository.clone()),
        link_pins_by_path(state_to, repository),
    )
}

/// [`diff_link_branches`] over the pins [`link_pins_by_path`] returned.
pub fn link_branch_changes(from_pins: &[LinkAtPath], to_pins: &[LinkAtPath]) -> Vec<LinkPinChange> {
    let from_pins = by_path(from_pins);
    to_pins
        .iter()
        .filter_map(|to| {
            let from = from_pins
                .get(to.path.as_str())
                .filter(|from| moves_only_branch(from, to))?;
            Some(pin_change(from, to))
        })
        .collect()
}

/// The links of a 3-way diff where either side moves only its branch from the base, which leaves
/// the link node as it is, settled as a merge settles their rows.
#[derive(Debug, Default)]
pub struct LinkBranchSettlement {
    /// The source's moves onto links the target leaves as the base holds them.
    pub stands: Vec<LinkPinChange>,
    /// The source's and the target's changes of each link both change otherwise.
    pub conflicts: Vec<(LinkPinChange, LinkPinChange)>,
}

/// Settles the links of one repository on all three sides where either side moves only its branch
/// from `base_pins`, whichever side it is: the source's move stands where the target leaves the
/// link as it was, and the two conflict where both change it otherwise. A link only the target
/// changes, or both change alike, is left out. Any other change of a link changes its node, which
/// the walk settles.
pub fn settle_link_branch_changes(
    base_pins: &[LinkAtPath],
    source_pins: &[LinkAtPath],
    target_pins: &[LinkAtPath],
) -> LinkBranchSettlement {
    let (base_pins, target_pins) = (by_path(base_pins), by_path(target_pins));
    let mut settlement = LinkBranchSettlement::default();
    for source in source_pins {
        let path = source.path.as_str();
        let (Some(&base), Some(&target)) = (base_pins.get(path), target_pins.get(path)) else {
            continue;
        };
        let repository = source.reference.repository();
        if base.reference.repository() != repository
            || target.reference.repository() != repository
            || !(moves_only_branch(base, source) || moves_only_branch(base, target))
        {
            continue;
        }
        if target.same_link(base) {
            if moves_only_branch(base, source) {
                settlement.stands.push(pin_change(base, source));
            }
        } else if !source.same_link(base) && !source.same_link(target) {
            settlement
                .conflicts
                .push((pin_change(base, source), pin_change(base, target)));
        }
    }
    settlement
}

fn by_path(pins: &[LinkAtPath]) -> HashMap<&str, &LinkAtPath> {
    pins.iter().map(|pin| (pin.path.as_str(), pin)).collect()
}

/// Whether `to` moves only its branch from `from`, which leaves its link node as it is.
fn moves_only_branch(from: &LinkAtPath, to: &LinkAtPath) -> bool {
    let (from_row, to_row) = (&from.reference, &to.reference);
    from_row.repository() == to_row.repository()
        && from_row.signature() == to_row.signature()
        && from.mount_source == to.mount_source
        && from_row.branch() != to_row.branch()
}

fn pin_change(from: &LinkAtPath, to: &LinkAtPath) -> LinkPinChange {
    let (from_row, to_row) = (&from.reference, &to.reference);
    LinkPinChange {
        link_path: to.path.clone(),
        link_repository: to_row.repository(),
        revision_from: from_row.signature(),
        revision_to: to_row.signature(),
        tracking_from: from_row.is_tracking(),
        tracking_to: to_row.is_tracking(),
    }
}

/// Repositories of the links that differ between `from_pins` and `to_pins`: a
/// path with a link on one side only, or with another link per
/// [`LinkAtPath::same_link`].
pub fn touched_link_repositories<'a>(
    from_pins: &'a [LinkAtPath],
    to_pins: &'a [LinkAtPath],
) -> impl Iterator<Item = RepositoryId> + 'a {
    let unmatched = |pins: &'a [LinkAtPath], others: &'a [LinkAtPath]| {
        pins.iter()
            .filter(move |link| !others.iter().any(|other| other.same_link(link)))
            .map(|link| link.reference.repository())
    };
    unmatched(from_pins, to_pins).chain(unmatched(to_pins, from_pins))
}

/// Returns true if `staged_node` is a staged change to an existing link itself (not an add or
/// remove), with no staged changes on the linked side.
pub async fn is_staged_link_update(
    staged_node: &Node,
    parent_repository: Arc<RepositoryContext>,
) -> Result<bool, LinkError> {
    if !staged_node.is_link()
        || !staged_node.is_staged()
        || staged_node.is_staged_add()
        || staged_node.is_staged_delete()
    {
        return Ok(false);
    }

    let link = staged_node.linked_node();
    let linked_repository = parent_repository.to_link_context(link.repository).await;
    // A pin the caller cannot read was staged from elsewhere, never by a stage in the link.
    let Some(linked_state) = skip_denied(
        (link.repository, ""),
        State::deserialize(linked_repository.clone(), link.revision),
    )
    .await
    .forward::<LinkError>("Failed deserializing linked state")?
    else {
        return Ok(true);
    };
    let has_staged_children = linked_state
        .node_has_staged_children(linked_repository, link.node)
        .await
        .forward::<LinkError>("Failed checking linked node children")?;
    Ok(!has_staged_children)
}

/// What a link pin move changes on disk, and the tree those changes are measured against.
struct LinkPinDiff {
    /// The changes from the pin in place to the pin asked for, spelled from the mount.
    changes: Arc<Vec<NodeChange>>,
    /// The pinned subtree as it stands, which the working tree is verified against.
    current: NodeMapping,
}

/// Realizes on-disk content changes when a link pin changes.
///
/// Deserializes the old and new link states, computes a 2-way diff scoped to
/// the linked node and spelled from the mount, verifies filesystem consistency,
/// and realizes the changes on disk. A provider holding its state is written
/// nothing of the link's content: it serves the link from its node, which moves to the new pin
/// ([`serve_link_pin`]).
///
/// Opens the filesystem operation the realize takes, so a caller already holding one calls
/// [`realize_link_pin_change_in_operation`] instead.
pub async fn realize_link_pin_change(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    link_context: Arc<RepositoryContext>,
    pin_change: LinkPinRealizeTarget,
) -> Result<(), LinkError> {
    if repository.file_system().holds_state() {
        return with_write_operation(&repository, token, async |operation| {
            serve_link_pin(&operation, &link_context, pin_change).await
        })
        .await;
    }
    let pin = ResolvedLinkPin::resolve(&link_context, pin_change).await?;
    realize_resolved_link_pin(repository, token, link_context, &pin).await
}

/// [`realize_link_pin_change`] for a pin already read against both revisions.
pub(crate) async fn realize_resolved_link_pin(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    link_context: Arc<RepositoryContext>,
    pin: &ResolvedLinkPin,
) -> Result<(), LinkError> {
    if repository.file_system().holds_state() {
        return with_write_operation(&repository, token, async |operation| {
            serve_resolved_link_pin(&operation, pin).await
        })
        .await;
    }
    let diff = link_pin_diff(&link_context, pin).await?;
    with_write_operation(&repository.clone(), token, async |operation| {
        realize_link_pin_diff(
            &operation,
            repository,
            link_context,
            pin.new_signature,
            diff,
            false,
        )
        .await
    })
    .await
}

/// [`realize_link_pin_change`] for a caller that already holds the filesystem operation.
///
/// A filesystem holds one operation at a time, and a link context shares its parent's provider, so
/// the realize takes the caller's rather than opening a second one on a frozen filesystem.
///
/// `overwrite_local` realizes the pin over local changes to the files it changes, which are
/// otherwise refused.
#[lore_macro::test_pub]
pub(crate) async fn realize_link_pin_change_in_operation(
    operation: &Arc<InstanceWriteOperationImpl>,
    repository: Arc<RepositoryContext>,
    link_context: Arc<RepositoryContext>,
    pin_change: LinkPinRealizeTarget,
    overwrite_local: bool,
) -> Result<(), LinkError> {
    if operation.holds_state() {
        return serve_link_pin(operation, &link_context, pin_change).await;
    }
    let pin = ResolvedLinkPin::resolve(&link_context, pin_change).await?;
    realize_resolved_link_pin_in_operation(
        operation,
        repository,
        link_context,
        &pin,
        overwrite_local,
    )
    .await
}

/// [`realize_link_pin_change_in_operation`] for a pin already read against both revisions.
pub(crate) async fn realize_resolved_link_pin_in_operation(
    operation: &Arc<InstanceWriteOperationImpl>,
    repository: Arc<RepositoryContext>,
    link_context: Arc<RepositoryContext>,
    pin: &ResolvedLinkPin,
    overwrite_local: bool,
) -> Result<(), LinkError> {
    if operation.holds_state() {
        return serve_resolved_link_pin(operation, pin).await;
    }
    let diff = link_pin_diff(&link_context, pin).await?;
    realize_link_pin_diff(
        operation,
        repository,
        link_context,
        pin.new_signature,
        diff,
        overwrite_local,
    )
    .await
}

/// Serves the link at `target`'s mount at its new pin through `operation`, whose provider holds
/// its state and serves a link from its node (ADR-00036): the link moves to the pin, mounting the
/// subtree `target` names, and a link whose new pin is none is taken away. The linked revisions
/// are read only to find a subtree mounted by its path.
async fn serve_link_pin(
    operation: &InstanceWriteOperationImpl,
    link_context: &Arc<RepositoryContext>,
    target: LinkPinRealizeTarget,
) -> Result<(), LinkError> {
    if target.new_signature == Hash::default() {
        return operation
            .place_link(&target.link_path, None, false)
            .await
            .forward::<LinkError>("Failed taking away the link");
    }
    let source = match target.mount_source {
        LinkMountSource::Node(node) => node,
        LinkMountSource::SamePath if target.current_node == ROOT_NODE => ROOT_NODE,
        LinkMountSource::SamePath => {
            return serve_resolved_link_pin(
                operation,
                &ResolvedLinkPin::resolve(link_context, target).await?,
            )
            .await;
        }
    };
    operation
        .repin_link(&target.link_path, target.new_signature, source)
        .await
        .forward::<LinkError>("Failed serving the link at its new pin")
}

/// Serves through `operation` the outermost link `chain` crosses, as the staged state holds it
/// once a change below it is folded up into its pin ([`propagate_link_chain`]), where the provider
/// holds its state: such a provider serves a nested link through the outermost link's pin
/// (ADR-00036). Nothing where `chain` crosses no link.
pub(crate) async fn serve_outermost_link(
    operation: &InstanceWriteOperationImpl,
    chain: &ResolvedLinkChain,
) -> Result<(), LinkError> {
    let Some(outermost) = chain.levels.first() else {
        return Ok(());
    };
    if !operation.holds_state() {
        return Ok(());
    }
    let node = outermost
        .state
        .node(outermost.repository.clone(), outermost.link_node_id)
        .await
        .forward::<LinkError>("Failed reading the outermost link")?;
    operation
        .place_link(
            &outermost.mount,
            Some(&node),
            execution_context().globals().force(),
        )
        .await
        .forward::<LinkError>("Failed serving the outermost link")
}

/// [`serve_link_pin`] of a pin already read against both revisions.
async fn serve_resolved_link_pin(
    operation: &InstanceWriteOperationImpl,
    pin: &ResolvedLinkPin,
) -> Result<(), LinkError> {
    operation
        .repin_link(&pin.link_path, pin.new_signature, pin.node_target)
        .await
        .forward::<LinkError>("Failed serving the link at its new pin")
}

/// [`realize_link_pin_change_in_operation`] for a cold path, boxed so it doesn't grow the future of
/// its caller. Boxed with an explicit `Send`, which a caller the realize reaches again needs.
pub(crate) fn realize_link_pin_change_boxed(
    operation: &Arc<InstanceWriteOperationImpl>,
    repository: Arc<RepositoryContext>,
    link_context: Arc<RepositoryContext>,
    pin_change: LinkPinRealizeTarget,
    overwrite_local: bool,
) -> crate::BoxFuture<'_, Result<(), LinkError>> {
    Box::pin(realize_link_pin_change_in_operation(
        operation,
        repository,
        link_context,
        pin_change,
        overwrite_local,
    ))
}

/// Diffs the pinned subtree between the two pins, spelled from the mount path, leaving out each
/// node both hold as it is, which only marks of a side's set it apart.
///
/// Reads state alone, so it runs outside the filesystem operation the realize needs.
async fn link_pin_diff(
    link_context: &Arc<RepositoryContext>,
    pin: &ResolvedLinkPin,
) -> Result<LinkPinDiff, LinkError> {
    let link_path = &pin.link_path;
    let current_tree = crate::state::NodeMapping {
        repository: link_context.clone(),
        state: pin.state_current.clone(),
        path: link_path.clone(),
        node: pin.node_current,
    };

    let mut changes = state::diff_collect_subtree(
        state::node_change_state(
            link_context,
            &pin.state_current,
            pin.node_current,
            link_path.clone(),
        )
        .await,
        state::node_change_state(
            link_context,
            &pin.state_target,
            pin.node_target,
            link_path.clone(),
        )
        .await,
        link_path.clone(),
        state::DiffFlags::empty(),
        FilterMode::View,
    )
    .await
    .forward::<LinkError>("Failed syncing target link")?;
    // A node both pins hold as it is, marked staged or dirty on a side, holds nothing to realize,
    // and a staged file's content may be on disk alone, which a check against the pin refuses.
    let marks = crate::change::Flags::Staged | crate::change::Flags::Dirty;
    changes.retain(|change| {
        change.action != crate::change::FileAction::Keep || !(change.flags - marks).is_empty()
    });
    Ok(LinkPinDiff {
        changes: Arc::new(changes),
        current: current_tree,
    })
}

/// Verifies the working tree against the changes the pin move makes, refusing where a local
/// modification would be overwritten, and returns the changes with what the check settled. Where
/// `carries_modes` is set, gives each file already holding its new content the change's
/// executable bit once every change of this mount has passed.
async fn verify_link_pin_diff(
    operation: &Arc<InstanceWriteOperationImpl>,
    link_context: Arc<RepositoryContext>,
    new_sig: Hash,
    diff: LinkPinDiff,
    carries_modes: bool,
) -> Result<VerifiedChanges, LinkError> {
    let LinkPinDiff { changes, current } = diff;
    if changes.is_empty() {
        return Ok(VerifiedChanges {
            changes,
            kept: Vec::new(),
        });
    }
    lore_info!(
        "Verifying {} link changes with local file system",
        changes.len()
    );

    let options = Arc::new(SyncOptions {
        revision: Some(new_sig.to_string()),
        ..Default::default()
    });

    sync_verify_filesystem(
        link_context.clone(),
        Arc::new(SyncVerifyArgs {
            changes,
            repository_current: link_context,
            operation: operation.clone(),
            current,
            options,
            carries_modes,
        }),
    )
    .await
    .forward::<LinkError>("Failed verifying local file system")
}

/// Verifies the working tree against the changes the pin move makes and realizes them there.
async fn realize_link_pin_diff(
    operation: &Arc<InstanceWriteOperationImpl>,
    repository: Arc<RepositoryContext>,
    link_context: Arc<RepositoryContext>,
    new_sig: Hash,
    diff: LinkPinDiff,
    overwrite_local: bool,
) -> Result<(), LinkError> {
    let verified = if overwrite_local {
        VerifiedChanges {
            changes: diff.changes,
            kept: Vec::new(),
        }
    } else {
        verify_link_pin_diff(operation, link_context, new_sig, diff, true).await?
    };
    apply_link_pin_changes(operation, repository, verified).await
}

/// Realizes each of `pins`, a pin move of the linked repository its context names, verifying the
/// working tree at every mount before it realizes any, so a local modification at one leaves the
/// content of every mount as it was. A mount whose verify passed can keep the executable bits it
/// set ([`verify_resolved_link_pins`]).
pub(crate) async fn realize_resolved_link_pins_in_operation(
    operation: &Arc<InstanceWriteOperationImpl>,
    repository: Arc<RepositoryContext>,
    pins: &[(Arc<RepositoryContext>, ResolvedLinkPin)],
) -> Result<(), LinkError> {
    let verified = verify_resolved_link_pins(operation, pins).await?;
    apply_verified_link_pins(operation, repository, pins, verified).await
}

/// The changes that realize each of `pins` in the working tree, verified against it at every
/// mount. Of the working tree this writes only the executable bit of a file already holding its
/// new content, at a mount once that mount's changes pass, so a mount whose verify passed can keep
/// the bits it set where another refuses. Takes the mounts in order, at most
/// [`MAX_CONCURRENT_LINK_TASKS`] at once, and none after the first it reaches in that order whose
/// verify failed, and returns that failure once the verify of every mount taken has run to its end
/// ([`try_join_links`]). Where the provider holds its state, there is nothing to verify.
pub(crate) async fn verify_resolved_link_pins(
    operation: &Arc<InstanceWriteOperationImpl>,
    pins: &[(Arc<RepositoryContext>, ResolvedLinkPin)],
) -> Result<Vec<VerifiedChanges>, LinkError> {
    if operation.holds_state() {
        return Ok(Vec::new());
    }
    try_join_links(
        pins.iter()
            .map(async |(link_context, pin)| {
                let diff = link_pin_diff(link_context, pin).await?;
                verify_link_pin_diff(
                    operation,
                    link_context.clone(),
                    pin.new_signature,
                    diff,
                    true,
                )
                .await
            })
            .collect(),
    )
    .await
}

/// Realizes `pins` with `verified`, the changes [`verify_resolved_link_pins`] verified, in the
/// working tree. Takes the mounts in order, at most [`MAX_CONCURRENT_LINK_TASKS`] at once, and none
/// after the first it reaches in that order whose realize failed, and returns that failure once the
/// realize of every mount taken has run to its end ([`try_join_links`]). Where the provider holds
/// its state, serves each link at its new pin instead ([`serve_resolved_link_pin`]).
#[lore_macro::test_pub]
pub(crate) async fn apply_verified_link_pins(
    operation: &Arc<InstanceWriteOperationImpl>,
    repository: Arc<RepositoryContext>,
    pins: &[(Arc<RepositoryContext>, ResolvedLinkPin)],
    verified: Vec<VerifiedChanges>,
) -> Result<(), LinkError> {
    if operation.holds_state() {
        for (_, pin) in pins {
            serve_resolved_link_pin(operation, pin).await?;
        }
        return Ok(());
    }
    try_join_links(
        verified
            .into_iter()
            .map(|changes| apply_link_pin_changes(operation, repository.clone(), changes))
            .collect(),
    )
    .await?;
    Ok(())
}

/// Realizes the verified changes of a pin move in the working tree.
async fn apply_link_pin_changes(
    operation: &Arc<InstanceWriteOperationImpl>,
    repository: Arc<RepositoryContext>,
    VerifiedChanges { changes, kept }: VerifiedChanges,
) -> Result<(), LinkError> {
    // The realize deletes before it moves, so a directory whose files move out is still occupied
    // when its own delete runs. A path the realize writes again is left to what it wrote.
    let written: HashSet<&str> = changes
        .iter()
        .filter(|change| change.action != crate::change::FileAction::Delete)
        .map(|change| change.path().as_lowercase_str())
        .collect();
    let mut emptied: Vec<RelativePath> = changes
        .iter()
        .filter(|change| {
            change.action == crate::change::FileAction::Delete
                && change.from.flags.node_type() == LoreNodeType::Directory
                && !written.contains(change.path().as_lowercase_str())
        })
        .map(|change| change.path().clone())
        .collect();
    emptied.sort_by(|left, right| left.as_str().cmp(right.as_str()));

    let stats: Arc<sync::SyncRealizeStats> = Arc::default();

    lore_debug!("Realize link changes");

    crate::fs::realize::realize_changes(
        repository,
        operation.clone(),
        changes,
        &kept,
        None, /* No subtrees */
        None,
        false, /* Not dry run */
        None,  /* Not a merge */
        Some(&crate::fs::realize::EmptiedDirectories::Excluded),
        false,
        stats,
    )
    .await
    .forward::<LinkError>("Failed synchronizing link changes")?;

    // Deepest first, so a directory is reached after the ones it holds.
    for path in emptied.iter().rev() {
        match operation.remove(path).await {
            Ok(()) => lore_debug!("Removed {path}, emptied by the subtree the mount now exposes"),
            Err(err) => lore_trace!("Kept {path}, which still holds something of its own: {err}"),
        }
    }

    Ok(())
}

/// Result of resolving a link path to its full context.
pub struct ResolvedLink {
    /// The module node at the link path
    pub link_node: Node,
    /// The linked repository context
    pub link_context: Arc<RepositoryContext>,
    /// The link reference metadata from the link registry
    pub link_reference: LinkReference,
    /// The repository that OWNS the link node (i.e. holds its registry entry).
    /// This is the top-level repository for a plain link, or the innermost
    /// containing linked repository for a nested link.
    pub parent_repository: Arc<RepositoryContext>,
    /// The owning repository's state that the link node lives in.
    pub parent_state: Arc<State>,
    /// Node id of the link within `parent_state`.
    pub local_node: NodeID,
}

/// Where the working tree materializes the subtree at `source` of a repository.
#[derive(Clone)]
pub(crate) struct Mount {
    pub path: RelativePath,
    pub source: RelativePath,
}

impl Mount {
    /// The main repository's, materialized whole at the root of the working tree.
    pub(crate) fn root() -> Self {
        Self {
            path: RelativePath::new(),
            source: RelativePath::new(),
        }
    }

    /// The mount at `path` of the subtree whose root is `node` in `link_state`, a linked
    /// repository's state.
    pub(crate) async fn of_link(
        link_context: &Arc<RepositoryContext>,
        link_state: &State,
        node: NodeID,
        path: RelativePath,
    ) -> Result<Self, StateError> {
        Ok(Self {
            source: link_source_path(link_context.clone(), link_state, node).await?,
            path,
        })
    }

    /// The mount showing `node` of `state` at `path`: both paths of `node`, in the repository and
    /// in the working tree, without the trailing names they share.
    pub(crate) async fn holding(
        repository: &Arc<RepositoryContext>,
        state: &State,
        node: NodeID,
        mut path: RelativePath,
    ) -> Result<Self, StateError> {
        let mut source = link_source_path(repository.clone(), state, node).await?;
        while !path.is_empty() && !source.is_empty() && fold_eq(path.name(), source.name()) {
            path.pop();
            source.pop();
        }
        Ok(Self { path, source })
    }

    /// Where the working tree holds `path`, a path of the repository, or `None` outside the
    /// subtree.
    pub(crate) fn spell(&self, path: &RelativePath) -> Option<RelativePath> {
        path.below(&self.source).map(|below| self.path.join(below))
    }

    /// The path of the repository the working tree holds at `path`, or `None` outside the mount.
    pub(crate) fn source_of(&self, path: &RelativePath) -> Option<RelativePath> {
        path.below(&self.path).map(|below| self.source.join(below))
    }

    /// [`Self::spell`] of `path`, a path of the repository as stored.
    pub(crate) fn spell_str(&self, path: &str) -> Option<RelativePath> {
        let Ok(path) = RelativePath::from_str(path);
        self.spell(&path)
    }
}

/// The path a link exposes from the repository it points at, as stored, so a
/// root mount is the empty path.
pub async fn link_source_path(
    link_context: Arc<RepositoryContext>,
    link_state: &State,
    source_node: NodeID,
) -> Result<RelativePath, StateError> {
    let source_path = link_state
        .node_path(link_context, source_node)
        .await
        .forward::<StateError>("Failed resolving link node")?;

    RelativePath::new_from_initial_path(source_path)
        .forward::<StateError>("Invalid link source path")
}

/// The source path a link node exposes, read from the revision it pins.
pub async fn pinned_source_path(
    link_context: Arc<RepositoryContext>,
    link_node: &Node,
) -> Result<RelativePath, StateError> {
    let link_state = State::deserialize(link_context.clone(), link_node.address.hash)
        .await
        .forward::<StateError>("Failed deserializing state")?;

    link_source_path(link_context, &link_state, link_node.child).await
}

/// Whether link node `to` exposes another subtree than `from`, the link it replaces at one path.
pub(crate) async fn link_remounted(
    link_context: &Arc<RepositoryContext>,
    from: &Node,
    to: &Node,
    state_to: &State,
) -> Result<bool, StateError> {
    if from.address.context != to.address.context {
        return Ok(true);
    }
    if from.address.hash == to.address.hash {
        return Ok(!from.mounts_same_source(to));
    }
    if from.mounts_root() && to.mounts_root() {
        return Ok(false);
    }
    let state_from = State::deserialize(link_context.clone(), from.address.hash)
        .await
        .forward::<StateError>("Failed deserializing state")?;
    let (from_mount, to_mount) = tokio::try_join!(
        link_source_path(link_context.clone(), &state_from, from.child),
        link_source_path(link_context.clone(), state_to, to.child),
    )?;
    Ok(from_mount.as_lowercase_str() != to_mount.as_lowercase_str())
}

/// Rejects an incoming mount whose source subtree nests with one `state_target` already holds, or
/// with another mount arriving in the same set of changes. A mount of the same folder is left to
/// the merge: one moving a link holds the mount it removes beside the one it adds.
///
/// Runs before realization: the realize loop clones a mount's content and stages
/// its node before the registry write that would reject it, so rejecting there
/// would leave untracked content behind with no merge state to abort.
pub async fn check_incoming_mount_overlaps(
    repository: Arc<RepositoryContext>,
    state_target: &State,
    changes: &[NodeChange],
) -> Result<(), StateError> {
    let mut incoming: Vec<(RepositoryId, RelativePath)> = Vec::new();

    for change in changes.iter() {
        if change.action == crate::change::FileAction::Delete
            || !change.to.mapping.node.is_valid_node_id()
        {
            continue;
        }

        let node = change.to.get_node().await?;

        if !node.is_link() {
            continue;
        }

        let link_id: RepositoryId = node.address.context.into();
        let link_context = repository.to_link_context(link_id).await;
        let Some(source_path) = skip_denied(
            (link_id, change.path().as_str()),
            pinned_source_path(link_context.clone(), &node),
        )
        .await?
        else {
            continue;
        };

        check_source_path_overlap(
            state_target,
            repository.clone(),
            link_context,
            source_path.clone(),
            change.path(),
            &[Mount::root()],
            change.from.mapping.node,
            SameFolder::Allow,
        )
        .await?;

        if let Some((_, other)) = incoming.iter().find(|(other_id, other_path)| {
            *other_id == link_id && SameFolder::Allow.overlap(&source_path, other_path)
        }) {
            return Err(InvalidArguments {
                reason: format!(
                    "incoming source path {} overlaps incoming source path {} in the same \
                     repository",
                    display_path(source_path.as_str()),
                    display_path(other.as_str()),
                ),
            }
            .into());
        }

        incoming.push((link_id, source_path));
    }

    Ok(())
}

/// Whether [`check_source_path_overlap`] refuses a mount of the same folder as another.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SameFolder {
    Refuse,
    Allow,
}

impl SameFolder {
    /// Whether two source subtrees overlap as this refuses. Compared case-insensitively: the two
    /// paths are read from the revisions their own mounts pin, so a case-only rename between
    /// those revisions leaves one spelling of a subtree both still address.
    fn overlap(self, left: &RelativePath, right: &RelativePath) -> bool {
        left.overlaps_ignore_case(right)
            && (self == Self::Refuse || left.as_lowercase_str() != right.as_lowercase_str())
    }
}

/// Refuses `source_path` of the repository of `link_context` where another mount of it in `state`
/// exposes a folder inside or above it, or, unless `same_folder` allows it, the same folder: the
/// working tree would hold the nodes they share twice, and a commit can read each of them from
/// only one place.
///
/// `source_path` must be the path as stored in the linked repository, so that it
/// compares directly against what the existing mounts resolve to.
/// `mount_path` is where the mount being written stands in the working tree, and `exclude_node` is
/// its node, which must not be compared against itself. `mounts` are where the working tree shows
/// `state`'s repository, so the refusal names both mounts as the working tree shows them.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn check_source_path_overlap(
    state: &State,
    repository: Arc<RepositoryContext>,
    link_context: Arc<RepositoryContext>,
    source_path: RelativePath,
    mount_path: &RelativePath,
    mounts: &[Mount],
    exclude_node: NodeID,
    same_folder: SameFolder,
) -> Result<(), StateError> {
    let link_list = state
        .link_list(repository.clone())
        .await
        .forward::<StateError>("Failed to list links")?;

    for link_reference in link_list.iter().filter(|reference| {
        reference.repository == link_context.id && reference.local_node != exclude_node
    }) {
        let Ok(link_node) = state
            .node(repository.clone(), link_reference.local_node)
            .await
        else {
            lore_debug!(
                "Skipping unresolvable link node {}",
                link_reference.local_node
            );
            continue;
        };

        let mounted_source = pinned_source_path(link_context.clone(), &link_node).await?;

        if !same_folder.overlap(&source_path, &mounted_source) {
            continue;
        }

        let link_path =
            link_source_path(repository.clone(), state, link_reference.local_node).await?;
        let link_path = mounts
            .iter()
            .find_map(|mount| mount.spell(&link_path))
            .unwrap_or(link_path);

        return Err(InvalidArguments {
            reason: format!(
                "mounting {} at {} overlaps the link already mounted at {} from source path {}",
                display_path(source_path.as_str()),
                display_path(mount_path.as_str()),
                display_path(link_path.as_str()),
                display_path(mounted_source.as_str()),
            ),
        }
        .into());
    }

    Ok(())
}

/// The path of the first link mounted at, inside or above `path`, in `state_staged` or
/// `state_current`. A link staged for delete counts: unstaging the delete would bring it back over
/// whatever was mounted there. `lore link remove` takes such a link out of the staged registry, so
/// the current registry is read as well, each link's node placed where the staged tree, which
/// keeps a node staged for delete, holds it.
#[lore_macro::test_pub]
pub(crate) async fn overlapping_link_mount(
    state_current: &State,
    state_staged: &State,
    repository: Arc<RepositoryContext>,
    path: &RelativePath,
) -> Result<Option<RelativePath>, StateError> {
    let mut link_references = state_staged.link_list(repository.clone()).await?;
    link_references.extend(state_current.link_list(repository.clone()).await?);
    for link_reference in link_references {
        let node = link_reference.local_node;
        let link_path = match state_staged
            .node_path_below(repository.clone(), node, ROOT_NODE)
            .await?
        {
            Some(link_path) => Some(link_path),
            None => {
                state_current
                    .node_path_below(repository.clone(), node, ROOT_NODE)
                    .await?
            }
        };
        if let Some(link_path) = link_path
            && path.overlaps_ignore_case(&link_path)
        {
            return Ok(Some(link_path));
        }
    }
    Ok(None)
}

/// A link's node and the repository that owns the mount, without consulting the
/// link registry.
struct LinkNodeAtPath {
    parent_repository: Arc<RepositoryContext>,
    parent_state: Arc<State>,
    local_node: NodeID,
    link_node: Node,
    link_context: Arc<RepositoryContext>,
}

/// Everything about a link that the tree alone answers.
///
/// Kept separate from [`resolve_link_at_path`] because the registry lookup is
/// the one part a link staged for removal can no longer satisfy.
async fn resolve_link_node_at_path(
    state: &Arc<State>,
    repository: Arc<RepositoryContext>,
    link_path: &str,
) -> Result<LinkNodeAtPath, LinkError> {
    let found = state
        .locate_node(repository.clone(), link_path)
        .await
        .forward::<LinkError>("Invalid path")?;

    if !found.is_valid() {
        return Err(InvalidPath {
            path: link_path.to_string(),
        }
        .into());
    }

    // The path may cross parent links, so the node and reference lookups target the registry of
    // the repository holding the link node.
    let (local_node, (parent_repository, parent_state)) =
        found.held((repository, state.clone())).into_parts();

    let link_node = parent_state
        .node(parent_repository.clone(), local_node)
        .await
        .forward::<LinkError>("Failed deserializing state")?;

    if !link_node.is_link() {
        return Err(NotALink {
            path: link_path.to_string(),
        }
        .into());
    }

    let link_context = parent_repository
        .to_link_context(link_node.address.context.into())
        .await;

    Ok(LinkNodeAtPath {
        parent_repository,
        parent_state,
        local_node,
        link_node,
        link_context,
    })
}

/// The linked repository's context for the link mounted at `link_path`.
///
/// A link's branch belongs to the repository it points at, so anything that
/// reads branch state for a link has to ask that repository rather than the one
/// holding the mount. Answers for a link staged for removal too, since the node
/// names the repository without the registry entry that staging the removal
/// dropped.
pub async fn link_context_at_path(
    repository: Arc<RepositoryContext>,
    link_path: &str,
) -> Result<Arc<RepositoryContext>, LinkError> {
    let (state_current, state_staged, _parent_branch) =
        State::deserialize_current_and_staged(repository.clone())
            .await
            .forward::<LinkError>("Failed deserializing state")?;
    let state = state_staged.unwrap_or(state_current);

    Ok(resolve_link_node_at_path(&state, repository, link_path)
        .await?
        .link_context)
}

/// Resolves a link by path to its full context.
///
/// Finds the node via `State::locate_node` (which descends through any parent
/// links), then looks up the node and its `LinkReference` in the OWNING
/// repository — the innermost containing repo for a nested link, not the
/// top-level one. `parent_repository`/`parent_state`/`local_node` identify
/// where the link's registry entry lives so callers repin the right registry.
pub async fn resolve_link_at_path(
    state: &Arc<State>,
    repository: Arc<RepositoryContext>,
    link_path: &str,
) -> Result<ResolvedLink, LinkError> {
    let LinkNodeAtPath {
        parent_repository,
        parent_state,
        local_node,
        link_node,
        link_context,
    } = resolve_link_node_at_path(state, repository, link_path).await?;

    let link_reference = parent_state
        .link_find(parent_repository.clone(), link_context.id, local_node)
        .await
        .forward::<LinkError>("Failed to find link")?;

    Ok(ResolvedLink {
        link_node,
        link_context,
        link_reference,
        parent_repository,
        parent_state,
        local_node,
    })
}

pub async fn validate_link_message_paths(
    state: &Arc<State>,
    repository: &Arc<RepositoryContext>,
    paths: impl IntoIterator<Item = &String>,
) -> Result<(), LinkError> {
    futures::future::try_join_all(paths.into_iter().map(|path| async move {
        match resolve_link_at_path(state, repository.clone(), path).await {
            Ok(_) => Ok(()),
            Err(error)
                if error.is_node_not_found()
                    || error.is_invalid_path()
                    || error.is_not_a_link() =>
            {
                Err(InvalidArguments {
                    reason: format!(
                        "Link message path '{path}' does not match any linked repository"
                    ),
                }
                .into())
            }
            Err(error) => Err(error)
                .forward_with::<LinkError, _>(|| format!("resolving link message path {path}")),
        }
    }))
    .await?;
    Ok(())
}

/// Whether `state` holds a link with its row at `path`.
pub(crate) async fn holds_link_at(
    state: &Arc<State>,
    repository: &Arc<RepositoryContext>,
    path: &str,
) -> Result<bool, LinkError> {
    match resolve_link_at_path(state, repository.clone(), path).await {
        Ok(_) => Ok(true),
        Err(error)
            if error.is_node_not_found()
                || error.is_invalid_path()
                || error.is_not_a_link()
                || error.is_link_not_found() =>
        {
            Ok(false)
        }
        Err(error) => Err(error).forward_with::<LinkError, _>(|| format!("resolving link {path}")),
    }
}

/// Updates a link pin when only the mount path is known.
///
/// Finds the module node at the mount path, then delegates to
/// `update_link_pin_by_node` to update the block tree and link registry.
pub async fn update_link_pin_by_path(
    state: &Arc<State>,
    repository: Arc<RepositoryContext>,
    link_path: &str,
    branch: BranchId,
    new_signature: Hash,
) -> Result<(), LinkError> {
    let resolved = resolve_link_at_path(state, repository.clone(), link_path).await?;

    update_link_pin_by_node(
        state,
        repository,
        resolved.link_context.id,
        branch,
        new_signature,
        resolved.link_reference.local_node,
    )
    .await
    .forward::<LinkError>("Failed to update link")
}

/// Whether a pin change also updates the working tree at the mount path.
///
/// A function that holds the write token takes or stores this choice. A function with no token of
/// its own takes [`LinkPinWrite`] instead. A token holder that has this choice as a value passes it
/// to such a function with [`Self::with_token`].
#[derive(Clone, Copy)]
pub enum LinkPinRealize {
    /// Realize the content delta on disk.
    WorkingTree,
    /// Leave the working tree alone.
    StateOnly,
}

impl LinkPinRealize {
    /// Pairs this choice with `token`, the write token for the repository whose working tree
    /// [`Self::WorkingTree`] changes.
    pub fn with_token(self, token: &RepositoryWriteToken) -> LinkPinWrite<'_> {
        match self {
            Self::WorkingTree => LinkPinWrite::WorkingTree(token),
            Self::StateOnly => LinkPinWrite::StateOnly,
        }
    }
}

/// [`LinkPinRealize`] with the write token needed to realize a pin in the working tree.
///
/// A function that holds no write token of its own takes this form. This lets it change the
/// working tree only with the token its caller provides.
#[derive(Clone, Copy)]
pub enum LinkPinWrite<'a> {
    /// Realize the content delta on disk, under the write token of the repository whose working
    /// tree it changes.
    WorkingTree(&'a RepositoryWriteToken),
    /// Do not change the working tree.
    StateOnly,
}

/// Atomically updates a link pin in the parent repository state.
///
/// Performs the common sequence of: realize on-disk content at the mount path,
/// stage the updated link node, and update the link registry. Does not serialize
/// state or flush the anchor — the caller is responsible for that.
#[allow(clippy::too_many_arguments)]
pub async fn stage_link_pin(
    repository: Arc<RepositoryContext>,
    state: &Arc<State>,
    link_context: &Arc<RepositoryContext>,
    link_path: RelativePath,
    link_node: Node,
    old_signature: Hash,
    new_signature: Hash,
    new_branch: BranchId,
    mount_source: LinkMountSource,
    realize: LinkPinWrite<'_>,
) -> Result<NodeID, LinkError> {
    // Only the working tree honours the view; the staged state takes the pin wherever the link
    // stands.
    let in_view = !repository
        .filter
        .excludes_tree(&link_path, true, FilterMode::View);
    let realize_token = match realize {
        LinkPinWrite::WorkingTree(token) if in_view && can_read(&repository, link_context.id) => {
            Some(token)
        }
        LinkPinWrite::WorkingTree(_) | LinkPinWrite::StateOnly => None,
    };
    let node_target = match mount_source {
        LinkMountSource::Node(node) if realize_token.is_none() => node,
        LinkMountSource::SamePath if realize_token.is_none() && link_node.mounts_root() => {
            ROOT_NODE
        }
        mount_source => {
            let pin = ResolvedLinkPin::resolve(
                link_context,
                LinkPinRealizeTarget {
                    link_path: link_path.clone(),
                    old_signature,
                    new_signature,
                    current_node: link_node.child,
                    mount_source,
                },
            )
            .await?;
            if let Some(token) = realize_token {
                realize_resolved_link_pin(repository.clone(), token, link_context.clone(), &pin)
                    .await?;
            }
            pin.node_target
        }
    };

    // Stage the link node with updated revision hash
    let mut staged_node = link_node;
    staged_node.address.hash = new_signature;
    staged_node.child = node_target;

    let staged_link_node = stage::stage_single_node(
        repository.clone(),
        state.clone(),
        link_path,
        staged_node,
        Arc::default(),
        None,
        FilterMode::empty(),
    )
    .await
    .forward::<LinkError>("Failed staging the link node")?;

    // Update link pin in the link registry
    state
        .link_update(
            repository.clone(),
            link_context.id,
            new_branch,
            new_signature,
            staged_link_node.node,
        )
        .await
        .forward::<LinkError>("Failed to update link")?;

    Ok(staged_link_node.node)
}

/// Which side decides a link pin that the two sides of a merge disagree on.
pub enum LinkPinResolution {
    /// Adopt the incoming pin only when the target left it at the base revision.
    /// Both sides having changed it is a conflict for the user to settle.
    ThreeWay(Arc<State>),
    /// Adopt the incoming pin whatever the target holds. For an operation whose
    /// target branch is required to already be merged into the incoming branch.
    Incoming,
}

/// A link whose pin the staged state took from the incoming state.
pub struct CarriedLinkPin {
    pub link_path: String,
    pub previous: Hash,
    pub adopted: Hash,
}

/// A link row for [`apply_link_pins`] to write.
pub struct PlannedLinkPin {
    pub link_path: String,
    link_node: Node,
    target: LinkReference,
    incoming: LinkReference,
    /// The node the link mounts at the pin it lands on, where it may differ from this branch's.
    remount: Option<NodeID>,
    /// The path the merged branch's remount exposes.
    exposes: Option<RelativePath>,
    /// The merged branch's row as this branch would store it, with the node it mounts.
    source: (LinkReference, NodeID),
}

impl PlannedLinkPin {
    /// The row left to the user, as a sibling row of its repository is.
    fn into_conflict(self) -> LinkPinConflict {
        LinkPinConflict {
            link_path: self.link_path,
            source: self.source.0,
            source_mount: self.source.1,
            target: self.target,
            target_mount: self.link_node.child,
        }
    }

    /// Where the link's mount lands at the pin it moves to.
    fn mount_source(&self) -> LinkMountSource {
        match self.remount {
            Some(node) => LinkMountSource::Node(node),
            None => LinkMountSource::SamePath,
        }
    }
}

/// A link row no single side of a merge owns: both changed its pin, branch, flags or mount away
/// from their common ancestor, or neither had an ancestor to change it from. Each side's mount is
/// a node of the revision that side pins.
pub struct LinkPinConflict {
    pub link_path: String,
    pub source: LinkReference,
    pub source_mount: NodeID,
    pub target: LinkReference,
    pub target_mount: NodeID,
}

/// What comparing the parent's link rows across a merge found.
#[derive(Default)]
pub struct LinkPinClassification {
    pub planned: Vec<PlannedLinkPin>,
    pub conflicts: Vec<LinkPinConflict>,
}

/// What comparing one link row across a merge found.
enum LinkPinClass {
    Planned(PlannedLinkPin),
    Conflict(LinkPinConflict),
}

/// Check the working tree against what [`apply_link_pins`] realizes for `planned`, refusing where a
/// local modification would be overwritten. Changes nothing in the working tree: the realize the
/// pins' application runs verifies again, and carries the executable bits then.
pub async fn verify_link_pins(
    operation: &Arc<InstanceWriteOperationImpl>,
    repository: &Arc<RepositoryContext>,
    planned: &[PlannedLinkPin],
) -> Result<(), LinkError> {
    for planned_pin in planned {
        let link_path = RelativePath::from_str(&planned_pin.link_path)
            .internal_with(|| format!("Invalid link path {}", planned_pin.link_path))?;
        let link_context = repository
            .to_link_context(planned_pin.link_node.address.context.into())
            .await;
        verify_link_pin_change(
            operation,
            repository,
            &link_context,
            LinkPinRealizeTarget {
                link_path,
                old_signature: planned_pin.target.signature(),
                new_signature: planned_pin.incoming.signature(),
                current_node: planned_pin.link_node.child,
                mount_source: planned_pin.mount_source(),
            },
        )
        .await?;
    }
    Ok(())
}

/// Check the working tree against what realizing `target`, a pin move of a link to
/// `link_context`, writes, refusing where a local modification would be overwritten.
pub(crate) async fn verify_link_pin_change(
    operation: &Arc<InstanceWriteOperationImpl>,
    repository: &Arc<RepositoryContext>,
    link_context: &Arc<RepositoryContext>,
    target: LinkPinRealizeTarget,
) -> Result<(), LinkError> {
    if repository
        .filter
        .excludes_tree(&target.link_path, true, FilterMode::View)
    {
        return Ok(());
    }
    let link_path = target.link_path.clone();
    let Some(pin) = skip_denied(
        (link_context.id, &link_path),
        ResolvedLinkPin::resolve(link_context, target),
    )
    .await?
    else {
        return Ok(());
    };
    let diff = link_pin_diff(link_context, &pin).await?;
    verify_link_pin_diff(
        operation,
        link_context.clone(),
        pin.new_signature,
        diff,
        false,
    )
    .await
    .map(drop)
}

/// The link node at `link_path` where it links `link_repository`, or `None` where the state has
/// no link to it there.
pub(crate) async fn link_node_to(
    state: &Arc<State>,
    repository: &Arc<RepositoryContext>,
    link_path: &str,
    link_repository: RepositoryId,
) -> Result<Option<(NodeID, Node)>, LinkError> {
    Ok(link_node_at_path(state, repository.clone(), link_path)
        .await?
        .filter(|(_, node)| RepositoryId::from(node.address.context) == link_repository))
}

/// The link node at `link_path`, or `None` when the state has no link there.
async fn link_node_at_path(
    state: &Arc<State>,
    repository: Arc<RepositoryContext>,
    link_path: &str,
) -> Result<Option<(NodeID, Node)>, LinkError> {
    let found = match state.locate_node(repository.clone(), link_path).await {
        Ok(found) => found,
        Err(err) if err.is_node_not_found() => return Ok(None),
        Err(err) => return Err(err).forward::<LinkError>("Failed resolving link path"),
    };
    let Some(node_id) = found.own_node().filter(NodeIDExt::is_valid_node_id) else {
        return Ok(None);
    };

    let node = state
        .node(repository, node_id)
        .await
        .forward::<LinkError>("Failed deserializing state")?;

    Ok(node.is_link().then_some((node_id, node)))
}

/// Whether `changes`, a merge's diff sorted by path, delete the link to `link_repository` at
/// `path` of the merge's target: a delete of a link to that repository at the path or of a
/// directory above it, a change leaving no link to that repository at the path, or one leaving no
/// directory above it. A delete of a node of another kind leaves the link, which the current
/// branch put in its place. The diff reports a move of the link's node or of a directory above it
/// only for a rename in case, which carries the link to the move's destination; a move elsewhere
/// it reports as a delete and an add, which deletes the link here.
#[lore_macro::test_pub]
pub(crate) fn merge_deletes_link(
    changes: &[NodeChange],
    path: &str,
    link_repository: RepositoryId,
) -> bool {
    let links = |side: &crate::change::NodeChangeState| {
        side.is_link() && RepositoryId::from(side.address.context) == link_repository
    };
    covering_paths(path).any(|(covering, at_link)| {
        changes_at(changes, covering).any(|change| {
            match (change.action == crate::change::FileAction::Delete, at_link) {
                (true, true) => links(&change.from),
                (true, false) => change.from.flags.is_directory(),
                (false, true) => !links(&change.to),
                (false, false) => !change.to.flags.is_directory(),
            }
        })
    })
}

/// The mounts of the links `base` holds at or below `scope`, or anywhere where `None`, that one
/// side of a merge removed while the other changed the link's row or the subtree it mounts. Each
/// side is a state with the branch it was committed on. Neither diff carries such a change: the
/// removal is one change at the mount, and the other side's is a pin or a row. A side linking the
/// repository at a path `base` does not link it at moved the link there rather than removed it.
pub(crate) async fn removed_links_changed_by_the_other_side(
    repository: &Arc<RepositoryContext>,
    base: &Arc<State>,
    sides: [(&Arc<State>, BranchId); 2],
    scope: Option<&RelativePath>,
) -> Result<Vec<RelativePath>, LinkError> {
    let base_rows = LinkRows::read(base, repository.clone()).await?;
    if base_rows.rows.is_empty() {
        return Ok(Vec::new());
    }
    let side_rows = tokio::try_join!(
        LinkRows::read(sides[0].0, repository.clone()),
        LinkRows::read(sides[1].0, repository.clone()),
    )?;
    let side_rows = [side_rows.0, side_rows.1];
    let mut base_branch = None;
    let mut mounts = Vec::new();
    for base_row in &base_rows.rows {
        let link_repository = base_row.repository;
        // A side that removed a link holds no row for its node.
        if side_rows
            .iter()
            .all(|rows| rows.row(base_row.local_node, link_repository).is_some())
        {
            continue;
        }
        let path = base
            .node_path(repository.clone(), base_row.local_node)
            .await
            .forward::<LinkError>("Failed resolving link node path")?;
        let mount =
            RelativePath::from_str(&path).internal_with(|| format!("Invalid link path {path}"))?;
        if scope.is_some_and(|scope| !scope.overlaps(&mount)) {
            continue;
        }
        let held = tokio::try_join!(
            row_at(repository, &side_rows[0], &path, link_repository),
            row_at(repository, &side_rows[1], &path, link_repository),
        )?;
        let held = [held.0, held.1];
        let (removing, changing, changed) = match &held {
            [None, Some(changed)] => (0, 1, changed),
            [Some(changed), None] => (1, 0, changed),
            _ => continue,
        };
        let Some(base_held) = row_at(repository, &base_rows, &path, link_repository).await? else {
            continue;
        };
        let base_branch = match base_branch {
            Some(branch) => branch,
            None => *base_branch.insert(parent_branch(base, repository).await?),
        };
        let unchanged = changed
            .0
            .same_row(sides[changing].1, &base_held.0, base_branch)
            && changed.1 == base_held.1;
        if !unchanged
            && !links_elsewhere(
                repository,
                &side_rows[removing],
                link_repository,
                &base_rows,
            )
            .await?
        {
            mounts.push(mount);
        }
    }
    Ok(mounts)
}

/// The row `rows` hold for the link at `path` of their state, to `link_repository` where given,
/// pinned at the revision its tree node carries, with the node it mounts.
#[lore_macro::test_pub]
pub(crate) async fn row_at(
    repository: &Arc<RepositoryContext>,
    rows: &LinkRows,
    path: &str,
    link_repository: impl Into<Option<RepositoryId>>,
) -> Result<Option<(LinkReference, NodeID)>, LinkError> {
    let Some((node_id, node)) = link_node_at_path(&rows.state, repository.clone(), path).await?
    else {
        return Ok(None);
    };
    let held_repository = RepositoryId::from(node.address.context);
    if link_repository
        .into()
        .is_some_and(|link_repository| link_repository != held_repository)
    {
        return Ok(None);
    }
    Ok(rows
        .row(node_id, held_repository)
        .map(|row| (row.with_signature(node.address.hash), node.child)))
}

/// Whether `rows` link `link_repository` at a path none of `base_rows` links it at.
async fn links_elsewhere(
    repository: &Arc<RepositoryContext>,
    rows: &LinkRows,
    link_repository: RepositoryId,
    base_rows: &LinkRows,
) -> Result<bool, LinkError> {
    let paths = async |rows: &LinkRows| {
        let mut paths = Vec::new();
        for row in rows
            .rows
            .iter()
            .filter(|row| row.repository == link_repository)
        {
            paths.push(
                rows.state
                    .node_path(repository.clone(), row.local_node)
                    .await
                    .forward::<LinkError>("Failed resolving link node path")?,
            );
        }
        Ok::<_, LinkError>(paths)
    };
    let base_paths = paths(base_rows).await?;
    Ok(paths(rows)
        .await?
        .iter()
        .any(|path| !base_paths.contains(path)))
}

/// The changes among `changes`, sorted by path, at `path`.
fn changes_at<'a>(changes: &'a [NodeChange], path: &str) -> impl Iterator<Item = &'a NodeChange> {
    let first = changes.partition_point(|change| change.path().as_str() < path);
    changes[first..]
        .iter()
        .take_while(move |change| change.path().as_str() == path)
}

/// A link a state holds: where it mounts, its node, and its row.
pub(crate) struct LinkMount {
    pub path: RelativePath,
    pub node: Node,
    pub row: LinkReference,
}

/// The links to `linked` that `state`, a state of `repository`, holds.
pub(crate) async fn mounts_of(
    repository: &Arc<RepositoryContext>,
    state: &State,
    linked: RepositoryId,
) -> Result<Vec<LinkMount>, LinkError> {
    let mut mounts = link_mounts(repository, state).await?;
    mounts.retain(|mount| mount.row.repository() == linked);
    Ok(mounts)
}

/// The links `state`, a state of `repository`, holds.
pub(crate) async fn link_mounts(
    repository: &Arc<RepositoryContext>,
    state: &State,
) -> Result<Vec<LinkMount>, LinkError> {
    let rows = state
        .link_list(repository.clone())
        .await
        .forward::<LinkError>("listing the links")?;
    try_join_links(
        rows.into_iter()
            .map(async |row| {
                let (path, node) = tokio::try_join!(
                    state.node_path(repository.clone(), row.local_node),
                    state.node(repository.clone(), row.local_node),
                )
                .forward::<LinkError>("reading a link")?;
                let Ok(path) = RelativePath::from_str(&path);
                Ok(LinkMount { path, node, row })
            })
            .collect(),
    )
    .await
}

/// A state's link rows, read once and sorted by the node and repository each names.
#[lore_macro::test_pub]
pub(crate) struct LinkRows {
    state: Arc<State>,
    rows: Vec<LinkReference>,
}

impl LinkRows {
    /// The rows `state` holds.
    #[lore_macro::test_pub]
    pub(crate) async fn read(
        state: &Arc<State>,
        repository: Arc<RepositoryContext>,
    ) -> Result<Self, LinkError> {
        let mut rows = state
            .link_list(repository)
            .await
            .forward::<LinkError>("Failed to list links")?;
        rows.sort_unstable_by_key(|row| (row.local_node, row.repository));
        Ok(Self {
            state: state.clone(),
            rows,
        })
    }

    /// The row of the link to `link_repository` at the node `local_node`.
    fn row(&self, local_node: NodeID, link_repository: RepositoryId) -> Option<LinkReference> {
        self.rows
            .binary_search_by_key(&(local_node, link_repository), |row| {
                (row.local_node, row.repository)
            })
            .ok()
            .map(|index| self.rows[index])
    }
}

/// Where `staged`, the rows of a merge's result, holds the link to `link_repository` at the node
/// `local_node` on `branch`, as its row resolves under the parent's `parent_branch`: the path it
/// stands at, which a move of the node or of a directory above it changes. `None` where the merge
/// removed the link, left it on another branch, or left the node linking another repository.
#[lore_macro::test_pub]
pub(crate) async fn merged_link_path(
    repository: &Arc<RepositoryContext>,
    staged: &LinkRows,
    local_node: NodeID,
    link_repository: RepositoryId,
    branch: BranchId,
    parent_branch: BranchId,
) -> Result<Option<RelativePath>, LinkError> {
    if !staged
        .row(local_node, link_repository)
        .is_some_and(|row| row.resolve_branch(parent_branch) == branch)
    {
        return Ok(None);
    }
    let path = staged
        .state
        .node_path(repository.clone(), local_node)
        .await
        .forward::<LinkError>("Failed resolving link node path")?;
    let path =
        RelativePath::from_str(&path).internal_with(|| format!("Invalid link path {path}"))?;
    Ok(Some(path))
}

/// The row `rows` hold for the link at `node_id`, pinned at the revision its tree node carries, or
/// `fallback`'s branch and flags where the registry has no row for it.
fn link_row(
    rows: &LinkRows,
    node_id: NodeID,
    node: &Node,
    fallback: &LinkReference,
) -> LinkReference {
    let link_id: RepositoryId = node.address.context.into();
    rows.row(node_id, link_id)
        .unwrap_or(LinkReference {
            repository: link_id,
            local_node: node_id,
            ..*fallback
        })
        .with_signature(node.address.hash)
}

/// The branch `state`'s revision was committed on, which its auto-following rows resolve to.
pub(crate) async fn parent_branch(
    state: &Arc<State>,
    repository: &Arc<RepositoryContext>,
) -> Result<BranchId, LinkError> {
    if state.metadata_hash().is_zero() {
        return Ok(BranchId::default());
    }
    Ok(state
        .revision_metadata(repository.clone())
        .await
        .forward::<LinkError>("Failed reading the branch a revision is on")?
        .branch)
}

/// The states a merge's link rows are compared between, with the branch each was committed on, and
/// the rows of the two the comparison looks rows up in.
struct LinkPinSides<'a> {
    staged: &'a Arc<State>,
    staged_branch: BranchId,
    incoming: LinkRows,
    incoming_branch: BranchId,
    base: Option<(LinkRows, BranchId)>,
}

/// Compare the parent's link rows across a merge, separating the ones the
/// incoming state changed on its own from the ones both sides changed.
///
/// The parent-level diff never carries a pin change, so the rows are compared
/// here instead. Where both sides follow their own parent's branch, the pin only
/// means something on the parent branch whose mirror produced it, so it moves by
/// the link's own branch merge. Links whose node is in `skip_nodes` keep the pin
/// that merge gave them. Those in `chosen`, whose pin a branch chose, merge the pin three ways
/// with the rest of the row.
pub fn classify_link_pins<'a>(
    repository: Arc<RepositoryContext>,
    state_staged: &'a Arc<State>,
    staged_branch: BranchId,
    state_incoming: &'a Arc<State>,
    resolution: LinkPinResolution,
    (skip_nodes, chosen): (&'a [NodeID], &'a [NodeID]),
) -> impl Future<Output = Result<LinkPinClassification, LinkError>> + 'a {
    classify_link_pins_except(
        repository,
        state_staged,
        staged_branch,
        state_incoming,
        resolution,
        (skip_nodes, chosen),
        &[],
    )
}

/// [`classify_link_pins`] read before the merge lands, for every link but those whose node is in
/// `left_out`.
///
/// A link merged in its own right lands at a pin its merge has yet to produce, which is what a
/// remount of it is read against, so the caller leaves it out.
pub fn classify_link_pins_before_merge<'a>(
    repository: Arc<RepositoryContext>,
    state_current: &'a Arc<State>,
    current_branch: BranchId,
    state_incoming: &'a Arc<State>,
    resolution: LinkPinResolution,
    left_out: &'a [NodeID],
    chosen: &'a [NodeID],
) -> impl Future<Output = Result<LinkPinClassification, LinkError>> + 'a {
    classify_link_pins_except(
        repository,
        state_current,
        current_branch,
        state_incoming,
        resolution,
        (&[], chosen),
        left_out,
    )
}

/// [`classify_link_pins`] over every link but those whose node is in `left_out`.
async fn classify_link_pins_except(
    repository: Arc<RepositoryContext>,
    state_staged: &Arc<State>,
    staged_branch: BranchId,
    state_incoming: &Arc<State>,
    resolution: LinkPinResolution,
    (skip_nodes, chosen): (&[NodeID], &[NodeID]),
    left_out: &[NodeID],
) -> Result<LinkPinClassification, LinkError> {
    let mut link_list = state_staged
        .link_list(repository.clone())
        .await
        .forward::<LinkError>("Failed to list links")?;
    link_list.retain(|link_reference| !left_out.contains(&link_reference.local_node));
    if link_list.is_empty() {
        return Ok(LinkPinClassification::default());
    }

    let state_base = match &resolution {
        LinkPinResolution::ThreeWay(state_base) => Some(state_base),
        LinkPinResolution::Incoming => None,
    };
    let (incoming_branch, incoming, base) = tokio::try_join!(
        parent_branch(state_incoming, &repository),
        LinkRows::read(state_incoming, repository.clone()),
        async {
            match state_base {
                Some(state_base) => Ok(Some((
                    LinkRows::read(state_base, repository.clone()).await?,
                    parent_branch(state_base, &repository).await?,
                ))),
                None => Ok(None),
            }
        },
    )?;
    let sides = LinkPinSides {
        staged: state_staged,
        staged_branch,
        incoming,
        incoming_branch,
        base,
    };

    // Classify every link before changing any of them, so a divergent row is
    // recorded with nothing carried.
    let classes = try_join_links(
        link_list
            .iter()
            .map(|link_reference| {
                classify_link_pin(&repository, &sides, (skip_nodes, chosen), link_reference)
            })
            .collect(),
    )
    .await?;

    let mut classification = LinkPinClassification::default();
    let mut unchanged = Vec::new();
    for (link_reference, class) in link_list.iter().zip(classes) {
        match class {
            Some(LinkPinClass::Planned(planned)) => classification.planned.push(planned),
            Some(LinkPinClass::Conflict(conflict)) => classification.conflicts.push(conflict),
            None => unchanged.push(link_reference),
        }
    }
    refuse_unread_rows_left_behind(&repository, &classification.planned, &unchanged).await?;
    // One pin holds every link of a repository, so a row carried or kept beside a sibling left to
    // the user is left to the user with it.
    let conflicted: HashMap<RepositoryId, Hash> = classification
        .conflicts
        .iter()
        .map(|conflict| (conflict.target.repository, conflict.source.signature))
        .collect();
    if conflicted.is_empty() {
        return Ok(classification);
    }
    let (siblings, planned) = std::mem::take(&mut classification.planned)
        .into_iter()
        .partition(|planned| conflicted.contains_key(&planned.target.repository));
    classification.planned = planned;
    classification
        .conflicts
        .extend(siblings.into_iter().map(PlannedLinkPin::into_conflict));
    let kept = try_join_links(
        unchanged
            .into_iter()
            .filter_map(|link_reference| {
                let pin = *conflicted.get(&link_reference.repository)?;
                Some(kept_beside_a_conflict(
                    &repository,
                    state_staged,
                    link_reference,
                    pin,
                ))
            })
            .collect(),
    )
    .await?;
    classification.conflicts.extend(kept.into_iter().flatten());
    Ok(classification)
}

/// The row `link_reference` keeps beside a conflicting row of its repository whose merged branch
/// pins `source_pin`, as the conflict between the two, or `None` where it pins that already or
/// `source_pin` lacks the subtree it mounts.
async fn kept_beside_a_conflict(
    repository: &Arc<RepositoryContext>,
    state_staged: &Arc<State>,
    link_reference: &LinkReference,
    source_pin: Hash,
) -> Result<Option<LinkPinConflict>, LinkError> {
    let (link_path, link_node) = tokio::try_join!(
        state_staged.node_path(repository.clone(), link_reference.local_node),
        state_staged.node(repository.clone(), link_reference.local_node),
    )
    .forward::<LinkError>("Failed resolving link node")?;
    let target = link_reference.with_signature(link_node.address.hash);
    if target.signature == source_pin {
        return Ok(None);
    }
    let link_context = repository.to_link_context(link_reference.repository).await;
    let (state_target, state_source) = tokio::try_join!(
        State::deserialize(link_context.clone(), target.signature),
        State::deserialize(link_context.clone(), source_pin),
    )
    .forward::<LinkError>("Failed deserializing state")?;
    let mount = link_source_path(link_context.clone(), &state_target, link_node.child)
        .await
        .forward::<LinkError>("Failed resolving the subtree a link exposes")?;
    let Some(source_mount) = state_source
        .locate_node(link_context, mount.as_str())
        .await
        .ok()
        .and_then(|found| found.own_node())
    else {
        return Ok(None);
    };
    Ok(Some(LinkPinConflict {
        link_path,
        source: target.with_signature(source_pin),
        source_mount,
        target,
        target_mount: link_node.child,
    }))
}

/// Whether this caller reads linked repository `id`: `repository` grants it, and it refused nothing
/// earlier in this call.
pub(crate) fn can_read(repository: &RepositoryContext, id: RepositoryId) -> bool {
    repository.can_read_link(id) && !denied(id)
}

/// Whether the caller can read the repository `id` linked at `path`. Where no read in this call
/// answered that yet, reads its revision `pin` to find out.
pub(crate) async fn readable(
    repository: &RepositoryContext,
    (id, pin): (RepositoryId, Hash),
    path: &str,
) -> Result<bool, LinkError> {
    if !repository.can_read_link(id) {
        return Ok(false);
    }
    if let Some(granted) = access(id) {
        return Ok(granted);
    }
    let link_context = repository.to_link_context(id).await;
    let read = skip_denied((id, path), State::deserialize(link_context, pin))
        .await
        .forward::<LinkError>("reading a linked repository")?;
    if read.is_some() {
        record_access(id, true);
    }
    Ok(read.is_some())
}

/// [`readable`], refusing the merge where the caller cannot read the repository.
pub(crate) async fn require_readable(
    repository: &RepositoryContext,
    link: (RepositoryId, Hash),
    path: &str,
) -> Result<(), LinkError> {
    if readable(repository, link, path).await? {
        Ok(())
    } else {
        refuse_unread_merge()
    }
}

/// The states of the two pins of a link, at the target's `link_node` and the incoming
/// `incoming_node`, and the subtree each mounts, where the two differ. Node ids do not compare
/// across revisions, so a subtree mount is read as a path from each revision it pins.
async fn read_remount(
    link_context: &Arc<RepositoryContext>,
    (link_node, target_pin): (&Node, Hash),
    (incoming_node, incoming_pin): (&Node, Hash),
) -> Result<Option<(Arc<State>, Arc<State>, RelativePath, RelativePath)>, LinkError> {
    let (state_target_pin, state_incoming_pin) = if incoming_pin == target_pin {
        let state = State::deserialize(link_context.clone(), target_pin)
            .await
            .forward::<LinkError>("Failed deserializing state")?;
        (state.clone(), state)
    } else {
        tokio::try_join!(
            State::deserialize(link_context.clone(), target_pin),
            State::deserialize(link_context.clone(), incoming_pin),
        )
        .forward::<LinkError>("Failed deserializing state")?
    };
    let (current_mount, incoming_mount) = tokio::try_join!(
        link_source_path(link_context.clone(), &state_target_pin, link_node.child),
        link_source_path(
            link_context.clone(),
            &state_incoming_pin,
            incoming_node.child
        ),
    )
    .forward::<LinkError>("Failed resolving the subtree a link exposes")?;
    Ok(
        (current_mount.as_lowercase_str() != incoming_mount.as_lowercase_str()).then_some((
            state_target_pin,
            state_incoming_pin,
            current_mount,
            incoming_mount,
        )),
    )
}

/// Refuses where `planned` moves a repository this caller cannot read and one of its rows in
/// `unchanged` stays at another pin, as one pin holds every link of a repository.
async fn refuse_unread_rows_left_behind(
    repository: &RepositoryContext,
    planned: &[PlannedLinkPin],
    unchanged: &[&LinkReference],
) -> Result<(), LinkError> {
    for planned in planned {
        let id = planned.target.repository;
        if unchanged
            .iter()
            .any(|row| row.repository == id && row.signature != planned.incoming.signature())
        {
            require_readable(
                repository,
                (id, planned.target.signature),
                &planned.link_path,
            )
            .await?;
        }
    }
    Ok(())
}

/// The refusal of a merge that has to read a linked repository this caller cannot read. It names
/// no link, so as not to tell the caller what it cannot read.
pub(crate) fn refuse_unread_merge<T>() -> Result<T, LinkError> {
    Err::<T, LinkError>(NotAuthorized.into()).forward(
        "This merge changes linked content you can't read. Ask someone with access to run it",
    )
}

/// [`classify_link_pins`] for one link.
async fn classify_link_pin(
    repository: &Arc<RepositoryContext>,
    sides: &LinkPinSides<'_>,
    (skip_nodes, chosen): (&[NodeID], &[NodeID]),
    link_reference: &LinkReference,
) -> Result<Option<LinkPinClass>, LinkError> {
    let link_path = sides
        .staged
        .node_path(repository.clone(), link_reference.local_node)
        .await
        .forward::<LinkError>("Failed resolving link node path")?;

    let link_node = sides
        .staged
        .node(repository.clone(), link_reference.local_node)
        .await
        .forward::<LinkError>("Failed deserializing state")?;
    let target_pin = link_node.address.hash;
    let target = link_reference.with_signature(target_pin);

    // An added or removed link has no row on one side; the tree carries it.
    let Some((incoming_node_id, incoming_node)) =
        link_node_at_path(&sides.incoming.state, repository.clone(), &link_path).await?
    else {
        return Ok(None);
    };
    if incoming_node.address.context != link_node.address.context {
        lore_debug!("Link {link_path} points at another repository on the incoming side");
        return Ok(None);
    }

    let incoming_pin = incoming_node.address.hash;
    // A link merged in its own right already holds the pin that merge produced, so its row is
    // compared on what else it carries.
    let pin_merged_already = skip_nodes.contains(&link_reference.local_node);
    let merged_pin = |row: LinkReference| {
        if pin_merged_already {
            row.with_signature(target_pin)
        } else {
            row
        }
    };
    let incoming_row = link_row(
        &sides.incoming,
        incoming_node_id,
        &incoming_node,
        link_reference,
    );
    let incoming = merged_pin(incoming_row);
    let row_unchanged = incoming.same_row(sides.incoming_branch, &target, sides.staged_branch);
    if row_unchanged && incoming_pin == target_pin && link_node.mounts_same_source(&incoming_node) {
        return Ok(None);
    }

    // The row both sides changed from, which the mount and the row are each judged against.
    let base = match &sides.base {
        Some((base_rows, base_branch)) => {
            link_node_at_path(&base_rows.state, repository.clone(), &link_path)
                .await?
                .map(|(base_node_id, base_node)| {
                    let base_row = merged_pin(link_row(
                        base_rows,
                        base_node_id,
                        &base_node,
                        link_reference,
                    ));
                    (base_node, base_row, *base_branch)
                })
        }
        None => None,
    };
    let left_at_base = |node: &Node, row: &LinkReference, branch: BranchId| {
        base.as_ref()
            .is_some_and(|(base_node, base_row, base_branch)| {
                base_node.address == node.address
                    && base_node.child == node.child
                    && base_row.same_row(*base_branch, row, branch)
            })
    };
    if left_at_base(&incoming_node, &incoming, sides.incoming_branch) {
        return Ok(None);
    }
    let three_way = sides.base.is_some();
    let mut conflicted = false;
    let carried = incoming_row.carried(sides.incoming_branch, sides.staged_branch);

    let link_id: RepositoryId = link_node.address.context.into();
    // A row this branch changed too cannot be merged without reading the repository.
    let two_sided = three_way && !left_at_base(&link_node, &target, sides.staged_branch);
    let unread = |link_path, link_node: Node| {
        if two_sided {
            return refuse_unread_merge();
        }
        Ok(Some(LinkPinClass::Planned(PlannedLinkPin {
            link_path,
            link_node,
            target,
            incoming: carried,
            remount: Some(incoming_node.child),
            exposes: None,
            source: (carried, incoming_node.child),
        })))
    };
    let reads = if two_sided {
        readable(repository, (link_id, target_pin), &link_path).await?
    } else {
        can_read(repository, link_id)
    };
    if !reads {
        return unread(link_path, link_node);
    }
    let link_context = repository.to_link_context(link_id).await;
    let mut remount = if link_node.mounts_root() && incoming_node.mounts_root() {
        None
    } else {
        let read = skip_denied(
            (link_id, &link_path),
            read_remount(
                &link_context,
                (&link_node, target_pin),
                (&incoming_node, incoming_pin),
            ),
        )
        .await?;
        match read {
            Some(remount) => remount,
            None => return unread(link_path, link_node),
        }
    };

    // This branch's remount, where the merged branch left the mount alone, with the revision the
    // merged branch pins, which a pin the merge carries has to hold it.
    let mut kept_mount = None;
    if three_way && let Some((_, state_incoming_pin, current_mount, incoming_mount)) = &remount {
        // The row comparison below cannot see a side that moved only the mount, so the mount is
        // judged against the base on its own.
        let base_mount = match base.as_ref() {
            Some((base_node, _, _)) if base_node.address.context == link_node.address.context => {
                Some(
                    pinned_source_path(link_context.clone(), base_node)
                        .await
                        .forward::<LinkError>("Failed resolving the subtree a link exposes")?,
                )
            }
            _ => None,
        };
        match base_mount.as_ref().map(RelativePath::as_lowercase_str) {
            Some(base) if base == current_mount.as_lowercase_str() => {}
            Some(base) if base == incoming_mount.as_lowercase_str() => {
                kept_mount = Some((state_incoming_pin.clone(), current_mount.clone()));
                remount = None;
            }
            _ => conflicted = true,
        }
    }

    if pin_merged_already && remount.is_none() && row_unchanged {
        lore_debug!(
            "Link node {} pin is owned by its own merge, leaving it",
            link_reference.local_node
        );
        return Ok(None);
    }

    let mut adopt_row = !row_unchanged;

    // Rows following their own parent's branch on both sides differ in the pin alone, which
    // resolves against whichever branch the state ends up on, so it moves by the link's own merge,
    // except where a branch chose the pin.
    if adopt_row
        && !chosen.contains(&link_reference.local_node)
        && incoming.foreign_branch(sides.incoming_branch).is_none()
        && target.foreign_branch(sides.staged_branch).is_none()
    {
        lore_debug!("Link {link_path} follows the parent branch, leaving its pin to its own merge");
        adopt_row = false;
    }

    if adopt_row && let Some((_, base_row, base_branch)) = base.as_ref() {
        if base_row.same_row(*base_branch, &incoming, sides.incoming_branch) {
            adopt_row = false;
        } else if !base_row.same_row(*base_branch, &target, sides.staged_branch) {
            conflicted = true;
        }
    } else if adopt_row && three_way {
        conflicted = true;
    }
    // The pin a link's own merge produced is on the linked branch this branch follows, so a row the
    // merged branch changed otherwise cannot land on it: the user chooses between the two.
    if adopt_row && pin_merged_already {
        conflicted = true;
    }
    if adopt_row
        && !conflicted
        && incoming_pin != target_pin
        && let Some((state_incoming_pin, current_mount)) = &kept_mount
    {
        conflicted = !state_incoming_pin
            .locate_node(link_context.clone(), current_mount.as_str())
            .await
            .is_ok_and(|found| found.is_valid_or_root());
    }

    let conflict = |source: LinkReference, source_mount: NodeID| {
        Ok(Some(LinkPinClass::Conflict(LinkPinConflict {
            link_path: link_path.clone(),
            source,
            source_mount,
            target,
            target_mount: link_node.child,
        })))
    };

    let remount = match remount {
        None => None,
        Some(_) if conflicted => return conflict(carried, incoming_node.child),
        Some((_, _, _, incoming_mount)) if adopt_row || incoming_pin == target_pin => {
            Some((incoming_mount, incoming_node.child))
        }
        Some((state_target_pin, _, _, incoming_mount)) => {
            // A remount the pin does not travel with lands at the pin this branch keeps, and one
            // that pin does not hold leaves the two sides' rows for the user to choose between.
            let node_id = state_target_pin
                .locate_node(link_context, incoming_mount.as_str())
                .await
                .ok()
                .and_then(|found| found.own_node());
            match node_id {
                Some(node_id) => Some((incoming_mount, node_id)),
                None => return conflict(carried, incoming_node.child),
            }
        }
    };
    if conflicted {
        return conflict(carried, incoming_node.child);
    }

    if !adopt_row && remount.is_none() {
        return Ok(None);
    }

    let (exposes, remount) = remount.unzip();
    Ok(Some(LinkPinClass::Planned(PlannedLinkPin {
        link_path,
        link_node,
        target,
        incoming: if adopt_row { carried } else { target },
        remount,
        exposes,
        source: (carried, incoming_node.child),
    })))
}

/// Write the rows [`classify_link_pins`] selected into the staged state.
pub async fn apply_link_pins(
    repository: Arc<RepositoryContext>,
    state_staged: &Arc<State>,
    planned: Vec<PlannedLinkPin>,
    realize: LinkPinWrite<'_>,
) -> Result<Vec<CarriedLinkPin>, LinkError> {
    let mut carried = Vec::new();
    for planned_pin in planned {
        let mount_source = planned_pin.mount_source();
        let PlannedLinkPin {
            link_path,
            link_node,
            target,
            incoming,
            exposes,
            ..
        } = planned_pin;

        let link_context = repository
            .to_link_context(link_node.address.context.into())
            .await;

        if target.signature() != incoming.signature() && can_read(&repository, link_context.id) {
            lore_info!(
                "Link {link_path} pin {} -> {} from merged branch",
                target.signature(),
                incoming.signature()
            );
        }
        if let Some(path) = &exposes {
            lore_info!("Link {link_path} exposes {path} from the merged branch");
        }

        stage_link_row(
            repository.clone(),
            state_staged,
            &link_context,
            &link_path,
            link_node,
            &target,
            &incoming,
            mount_source,
            realize,
        )
        .await?;

        carried.push(CarriedLinkPin {
            link_path,
            previous: target.signature(),
            adopted: incoming.signature(),
        });
    }

    Ok(carried)
}

/// Check the working tree against what [`apply_resolved_link_pin`] realizes for `chosen`, refusing
/// where a local modification would be overwritten.
pub async fn verify_resolved_link_pin(
    operation: &Arc<InstanceWriteOperationImpl>,
    repository: &Arc<RepositoryContext>,
    state_staged: &Arc<State>,
    link_path: &str,
    chosen: &LinkReference,
    chosen_mount: NodeID,
) -> Result<(), LinkError> {
    let link_path_rel = RelativePath::from_str(link_path)
        .internal_with(|| format!("Invalid link path {link_path}"))?;
    let resolved = resolve_link_at_path(state_staged, repository.clone(), link_path).await?;
    verify_link_pin_change(
        operation,
        repository,
        &resolved.link_context,
        LinkPinRealizeTarget {
            link_path: link_path_rel,
            old_signature: resolved.link_node.address.hash,
            new_signature: chosen.signature(),
            current_node: resolved.link_node.child,
            mount_source: LinkMountSource::Node(chosen_mount),
        },
    )
    .await
}

/// Move the row at `link_path` to `chosen`, mounting `chosen_mount`, a node of the revision
/// `chosen` pins, and realizing the content change at the mount as `realize` says.
pub async fn apply_resolved_link_pin(
    repository: Arc<RepositoryContext>,
    state_staged: &Arc<State>,
    link_path: &str,
    chosen: LinkReference,
    chosen_mount: NodeID,
    realize: LinkPinWrite<'_>,
) -> Result<(), LinkError> {
    let resolved = resolve_link_at_path(state_staged, repository.clone(), link_path).await?;
    let current = resolved
        .link_reference
        .with_signature(resolved.link_node.address.hash);
    stage_link_row(
        repository,
        state_staged,
        &resolved.link_context,
        link_path,
        resolved.link_node,
        &current,
        &chosen,
        LinkMountSource::Node(chosen_mount),
        realize,
    )
    .await
    .map(drop)
}

/// Write `chosen` over the row `current` at `link_path`, pin, branch and flags together, mounting
/// `mount_source` and realizing the content change at the mount. Returns the staged link node, and
/// does nothing where the row already is `chosen` at that mount.
#[allow(clippy::too_many_arguments)]
pub async fn stage_link_row(
    repository: Arc<RepositoryContext>,
    state: &Arc<State>,
    link_context: &Arc<RepositoryContext>,
    link_path: &str,
    link_node: Node,
    current: &LinkReference,
    chosen: &LinkReference,
    mount_source: LinkMountSource,
    realize: LinkPinWrite<'_>,
) -> Result<NodeID, LinkError> {
    if current.stores_same(chosen)
        && matches!(mount_source, LinkMountSource::Node(mount) if mount == link_node.child)
    {
        return Ok(current.local_node);
    }
    let link_path_rel = RelativePath::from_str(link_path)
        .internal_with(|| format!("Invalid link path {link_path}"))?;

    let node = stage_link_pin(
        repository.clone(),
        state,
        link_context,
        link_path_rel,
        link_node,
        current.signature(),
        chosen.signature(),
        chosen.branch(),
        mount_source,
        realize,
    )
    .await?;

    if current.flags() != chosen.flags() {
        state
            .link_replace(
                repository,
                LinkReference {
                    local_node: node,
                    ..*chosen
                },
            )
            .await
            .forward::<LinkError>("Failed to update link flags")?;
    }
    Ok(node)
}

/// [`classify_link_pins`] followed by [`apply_link_pins`].
pub async fn merge_link_pins(
    repository: Arc<RepositoryContext>,
    state_staged: &Arc<State>,
    staged_branch: BranchId,
    state_incoming: &Arc<State>,
    resolution: LinkPinResolution,
    realize: LinkPinWrite<'_>,
    skip_nodes: &[NodeID],
) -> Result<Vec<CarriedLinkPin>, LinkError> {
    let classification = classify_link_pins(
        repository.clone(),
        state_staged,
        staged_branch,
        state_incoming,
        resolution,
        (skip_nodes, &[]),
    )
    .await?;
    // Only a three-way comparison leaves a row for the user to settle.
    if let Some(conflict) = classification.conflicts.first() {
        return Err(LinkError::internal(format!(
            "Link conflict at {}: the incoming row cannot be carried over this branch's",
            conflict.link_path
        )));
    }

    Box::pin(apply_link_pins(
        repository,
        state_staged,
        classification.planned,
        realize,
    ))
    .await
}

/// Result of checking whether a link is eligible for a merge operation.
pub enum LinkMergeEligibility {
    /// The link is eligible for merge.
    Eligible,
    /// The link should be silently skipped (inaccessible remote or branch not found).
    Skip,
    /// The link has auto-follow disabled — this is a hard error.
    AutoFollowDisabled,
}

/// Checks whether a linked repository is eligible for merge operations.
///
/// Returns `Eligible` if the link is auto-follow enabled, the remote is
/// accessible, and the target branch exists. Returns `Skip` for silent
/// skips (inaccessible link or branch not found). Returns
/// `AutoFollowDisabled` when the link has auto-follow off.
pub async fn check_link_merge_eligible(
    link_context: &Arc<RepositoryContext>,
    link_reference: &LinkReference,
    target_branch: BranchId,
) -> LinkMergeEligibility {
    if !link_reference.auto_follows() {
        return LinkMergeEligibility::AutoFollowDisabled;
    }

    let refused = match link_context.remote().await {
        Ok(remote) => match branch::load_remote(remote, link_context.id, target_branch).await {
            Ok(_) => return LinkMergeEligibility::Eligible,
            Err(err) => is_refusal(&err),
        },
        Err(err) => is_refusal(&err),
    };
    if refused {
        record_access(link_context.id, false);
    }
    LinkMergeEligibility::Skip
}

/// Checks whether a linked repository has content divergence between two branches.
///
/// Computes a diff3 between the source branch revision and the current pin revision.
/// Returns `true` if there are changes or conflicts that require a real merge.
/// Returns `false` if the branches haven't diverged (e.g., one side is ahead of the
/// other with no conflicting changes), meaning a merge would produce no content changes
/// and can be skipped.
pub async fn link_has_content_divergence(
    link_context: &Arc<RepositoryContext>,
    source_branch: BranchId,
    source_revision: Hash,
    current_branch: BranchId,
    current_revision: Hash,
) -> bool {
    // Diff over the full tree. A view-scoped diff finds no divergence where every incoming change
    // is out of view.
    let diff = Box::pin(crate::branch::diff3_collect(
        link_context.to_full_tree_context(),
        source_branch,
        source_revision,
        current_branch,
        current_revision,
        None,
        false,
        false,
    ))
    .await;

    match diff {
        Ok(d) => !d.changes.is_empty() || !d.conflicts.is_empty(),
        Err(e) => {
            // Log the failure so it doesn't disappear silently — assuming
            // divergence here means the caller will create a synthetic merge
            // revision when the cause was actually a transient failure
            // (network, missing fragment). Surface enough context for a
            // user looking at logs to find this site.
            crate::lore_warn!(
                "link_has_content_divergence: diff3 failed for repo {}, \
                 source revision {source_revision} on branch {source_branch}, \
                 current revision {current_revision} on branch {current_branch}. \
                 Assuming divergence. Cause: {e}",
                link_context.id
            );
            true
        }
    }
}

/// Extracts the mount prefix from a full path given a link-relative path.
///
/// Given a full path through a mount point (e.g. `linked/repo/src/data.txt`)
/// and a link-relative path (e.g. `src/data.txt`), returns the mount prefix
/// (`linked/repo`).
pub fn link_mount_prefix(full_path: &str, link_relative: &str) -> String {
    if link_relative.is_empty() {
        return full_path.to_string();
    }
    let trimmed = full_path
        .strip_suffix(link_relative)
        .unwrap_or(full_path)
        .trim_end_matches('/');
    trimmed.to_string()
}
