// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use futures::FutureExt;
use lore_base::lore_spawn;
use lore_error_set::prelude::*;
use serde::Serialize;

use crate::branch;
use crate::branch::merge;
use crate::branch::merge::MergeType;
use crate::change::NodeChange;
use crate::errors::*;
use crate::event::LoreEvent;
use crate::filter;
use crate::filter::FilterInstance;
use crate::filter::FilterMode;
use crate::find;
use crate::find::FindError;
use crate::fs::filesystem_provider::FsError;
use crate::fs::filesystem_provider::InstanceReadOperation;
use crate::fs::filesystem_provider::InstanceReadOperationImpl;
use crate::fs::filesystem_provider::InstanceWriteOperation;
use crate::fs::filesystem_provider::InstanceWriteOperationImpl;
use crate::fs::filesystem_provider::with_write_operation;
use crate::fs::hold;
use crate::fs::realize::realize_state;
use crate::history;
use crate::interface::LoreBranchLocation;
use crate::interface::LoreFileAction;
use crate::interface::LoreString;
use crate::layer;
use crate::layer::Layer;
use crate::lore::BranchId;
use crate::lore::Hash;
use crate::lore::RepositoryId;
use crate::lore::execution_context;
use crate::lore_debug;
use crate::lore_info;
use crate::lore_trace;
use crate::progress::DiscoveryStats;
use crate::repository;
use crate::repository::MERGE_ARTIFACT_SUFFIXES;
use crate::repository::RepositoryContext;
use crate::repository::RepositoryWriteToken;
use crate::revision;
use crate::revision::ResolveSearchLocation;
use crate::runtime::check_cancelled;
use crate::runtime::no_cancel;
use crate::state;
use crate::state::RecordedModifiedTimes;
use crate::state::State;
use crate::state::StateError;
use crate::util::path::RelativePath;
use crate::util::serde::u8_as_bool;

/// Source and target revisions selected for a sync.
#[repr(C)]
#[derive(
    Clone, PartialEq, Debug, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionSyncTargetEventData {
    /// Remote URL
    pub remote: LoreString,
    /// Repository identifier
    pub repository: RepositoryId,
    /// Branch identifier (if any)
    pub branch: BranchId,
    /// Branch name (if any)
    pub branch_name: LoreString,
    /// Current (source) revision identifier
    pub source_revision: Hash,
    /// Current (source) revision number
    pub source_revision_number: u64,
    /// Target revision identifier
    pub target_revision: Hash,
    /// Target revision number
    pub target_revision_number: u64,
    /// Flag indicating revision is the latest revision of the branch
    pub is_latest: u8,
    /// Flag indicating revision was from local revision history, not remote
    pub local: u8,
    /// Remote configured for the repository.
    pub remote_available: u8,
    /// Remote branch query returned an authoritative answer, identity is authorized to access the repository.
    pub remote_authorized: u8,
    /// No valid login reached the remote: none is stored for its server, it expired and could not
    /// be refreshed, or the remote rejected the token presented.
    pub remote_unauthenticated: u8,
}

/// Progress counters reported while a sync updates the working files.
#[repr(C)]
#[derive(
    Clone, PartialEq, Debug, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionSyncProgressEventData {
    /// Number of files updated so far.
    pub file_update: usize,
    /// Total number of files to update.
    pub file_update_total: usize,
    /// Number of files deleted so far.
    pub file_delete: usize,
    /// Total number of files to delete, which can grow while a sync runs.
    pub file_delete_total: usize,
    /// Number of files merged automatically so far.
    pub file_automerge: usize,
    /// Number of files with conflicts so far.
    pub file_conflict: usize,
    /// Number of bytes updated so far.
    pub bytes_update: u64,
    /// Total number of bytes to update.
    pub bytes_update_total: u64,
    /// Flag indicating discovery of the work to do has finished.
    #[serde(with = "u8_as_bool")]
    pub discovery_complete: u8,
}

/// The revision that resulted from a sync.
#[repr(C)]
#[derive(
    Clone, PartialEq, Debug, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionSyncRevisionEventData {
    /// Branch (if any)
    pub branch: BranchId,
    /// Resulting revision hash signature
    pub revision: Hash,
    /// Resulting revision number, or 0 if sync resulted in a merge
    pub revision_number: u64,
    /// Sync resulted in a staged merge revision
    #[serde(with = "u8_as_bool")]
    pub flag_merge: u8,
    /// Sync resulted in a staged merged revision with conflicts
    #[serde(with = "u8_as_bool")]
    pub flag_conflict: u8,
}

#[error_set]
pub enum SyncError {
    Cancelled,
    InvalidArguments,
    WriteRequired,
    NoRemote,
    RevisionNotFound,
    LocalModifications,
    Disconnected,
    NotAuthenticated,
    NotAuthorized,
    SlowDown,
    Maintenance,
    AlreadyLinked,
    BranchAdvanced,
    BranchAlreadyExists,
    BranchNotFound,
    Conflict,
    DeleteCurrent,
    DeleteDefault,
    DeleteProtected,
    Divergent,
    FileNotFound,
    IdenticalMetadata,
    InvalidNodeHierarchy,
    InvalidPath,
    LayerNotFound,
    LinkNotFound,
    LinkPinsDiverge,
    LinkPathNotFound,
    LockNotFound,
    LockNotOwned,
    MaxHistorySearchDepth,
    NodeNotFound,
    NotALayer,
    NotALink,
    NotFound,
    NothingStaged,
    NotSupported,
    RepositoryAlreadyExists,
    RepositoryNotFound,
    SharedStoreNotFound,
    TokenNotFound,
    AddressNotFound,
    NotConnected,
    Oversized,
    PayloadNotFound,
    MissingIdentity,
}

impl From<FsError> for SyncError {
    fn from(value: FsError) -> Self {
        Err::<(), _>(value)
            .forward::<SyncError>("Failed during internal filesystem operation")
            .unwrap_err()
    }
}

/// Details of a single file changed by a sync.
#[repr(C)]
#[derive(
    Clone, PartialEq, Debug, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionSyncFileEventData {
    /// Path of the file, relative to the root of the working tree.
    pub path: LoreString,
    /// Size of the file in bytes.
    pub size: u64,
    /// Action applied to the file.
    pub action: LoreFileAction,
    /// Flag indicating the entry is a file rather than a directory.
    pub flag_file: u8,
}

#[derive(Clone, Debug)]
pub struct SyncOptions {
    /// Optional revision specifier to sync to
    pub revision: Option<String>,
    /// Keep local changes: a change that would replace local work is left undone and the local
    /// work kept as it is. A move or a rename in case alone that meets local work leaves the
    /// entries it moves under their old path, while the tree spells them as the revision does.
    pub forward_changes: bool,
    /// Reset local modified files to match incoming revision
    pub reset: bool,
    /// Force hash checks of files
    pub force_hash_check: bool,
    /// Filter mode for diff operations during sync
    pub filter_mode: FilterMode,
    /// Root files for dependency-based selective sync.
    /// When empty: sync all files (existing behavior).
    pub root_files: Vec<String>,
    /// Tags to filter dependencies by during resolution.
    pub dependency_tags: Vec<String>,
    /// Follow transitive dependencies recursively.
    pub dependency_recursive: bool,
    /// Maximum dependency traversal depth. 0 means unlimited.
    pub dependency_depth_limit: u32,
    /// View filter file the working tree is to be left materialized under. When absent the
    /// instance keeps the view it holds.
    pub view: Option<PathBuf>,
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            revision: None,
            forward_changes: false,
            reset: false,
            force_hash_check: false,
            filter_mode: FilterMode::View,
            root_files: Vec::new(),
            dependency_tags: Vec::new(),
            dependency_recursive: false,
            dependency_depth_limit: 0,
            view: None,
        }
    }
}

/// The view the working tree is to be left materialized under, parsed from the file naming it,
/// and the bytes it was parsed from.
///
/// `None` keeps the view the instance holds, which is every sync that carries the tree between
/// revisions alone.
///
/// A named file that cannot be read is refused rather than read as no rules at all, which is what
/// [`filter::load_filter`] answers for an unreadable file and would mean the whole repository in
/// view here.
///
/// The two options refused are the ones a view change cannot be carried alongside. A reset diffs
/// the working tree against the target state, a walk that asks one view for both sides, and a
/// dependency set is resolved against the target revision alone, so the changes it keeps are no
/// longer the difference between two views.
async fn sync_load_view(
    options: &SyncOptions,
) -> Result<Option<(FilterInstance, Vec<u8>)>, SyncError> {
    let Some(path) = options.view.as_deref() else {
        return Ok(None);
    };
    if options.reset {
        return Err(InvalidArguments {
            reason: "Unable to change the view of a sync that resets the working tree".into(),
        }
        .into());
    }
    if !options.root_files.is_empty() {
        return Err(InvalidArguments {
            reason: "Unable to change the view of a sync restricted to a dependency set".into(),
        }
        .into());
    }

    let view_file = Vec::from(
        lore_io::IoDriver::global()
            .read_file_bytes(path)
            .await
            .internal_with(|| format!("Failed to read view filter {}", path.display()))?,
    );
    let view = filter::parse_filter(&view_file, path).forward_with::<SyncError, _>(|| {
        format!("Failed to parse view filter {}", path.display())
    })?;
    Ok(Some((view, view_file)))
}

/// Publishes `view_file`, the bytes of the view file the working tree now stands under, in the
/// instance's own directory.
///
/// Written after the tree and the anchor, so an interrupted apply leaves the instance under the
/// view it started from: the same change set is computed again on a re-run and carries the tree the
/// rest of the way. Published first it would leave the instance naming a view the tree only partly
/// holds, which nothing afterwards can tell from a finished apply.
///
/// The I/O driver's atomic whole-file write publishes it: a temporary sibling, synced to disk with
/// its parent directory, renamed over the target. A reader sees the previous view or the new one,
/// and a failed write leaves the previous one rather than a view short of rules. A sibling left by
/// a write stopped part way is named with [`repository::TEMP_FILE_EXTENSION`], which the ignore
/// filter excludes and the working-tree scanners skip.
async fn sync_store_view(
    repository: &Arc<RepositoryContext>,
    view_file: Vec<u8>,
) -> Result<(), SyncError> {
    let path = repository.dot_dir_path()?.join(repository::VIEW_FILTER);
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(repository::TEMP_FILE_EXTENSION);
    lore_io::IoDriver::global()
        .write_file_segments_atomic(
            temporary,
            &path,
            &lore_io::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true),
            vec![view_file],
            true,
            (),
        )
        .await
        .internal_with(|| format!("Failed to write view filter {}", path.display()))?;
    Ok(())
}

/// Records `revision` as `branch`'s latest, convergent, and as the revision last synced to. The
/// caller passes only a revision known to be on the remote's history line for the branch: the
/// remote latest, or a revision [`revision_advances_branch_latest`] finds the remote holds at its
/// number.
async fn sync_store_branch_latest(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    revision: Hash,
) -> Result<(), SyncError> {
    let local_latest = branch::load_latest(repository.clone(), branch)
        .await
        .unwrap_or_default();
    branch::store_synced_latest(&repository, branch, local_latest, revision)
        .await
        .forward::<SyncError>("Failed to store revision as current branch latest")
}

/// Where the branch being synced stands, for the branch latest decision.
#[lore_macro::test_pub]
struct SyncBranchLatest {
    /// The branch's latest on the remote, zero where the remote did not answer for it.
    remote_latest: Hash,
    /// The branch's latest as recorded locally.
    local_latest: Hash,
    /// The local latest is not known to stand in the remote's history.
    diverged: bool,
    /// The branch the revision being synced to was taken on.
    target: BranchId,
    /// The branch the instance is on, which `remote_latest` was read for.
    anchor: BranchId,
}

/// Advances the local latest of the branch each link of `synced_to`, the remote's revision a sync
/// carried the working tree to on `branch` from `synced_from`, resolves to onto the revision the
/// link pins, where the sync moved the pin and the local latest is on the new pin's history
/// ([`branch::advance_latest`]), so a commit through the link replaces the pin. The links of each
/// revision a moved link pins are followed the same way against the revision it pinned before, to
/// [`state::MAX_LINK_DEPTH`] links deep, the outermost reaching a branch first.
///
/// Reads only what the instance holds, through contexts that never connect
/// ([`RepositoryContext::to_local_link_context`]), so a linked repository whose revisions are not
/// held here, refused ones included, keeps its latest, as does one whose latest cannot be advanced.
/// A latest left behind its pin is replaced by the next commit through the link instead. Boxed by
/// its caller, as it walks every link.
#[lore_macro::test_pub]
async fn advance_link_latests(
    repository: &Arc<RepositoryContext>,
    synced_from: Arc<State>,
    synced_to: Arc<State>,
    branch: BranchId,
) {
    let mut reached = std::collections::HashSet::new();
    let mut level = vec![(repository.clone(), Some(synced_from), synced_to, branch)];
    for _ in 0..state::MAX_LINK_DEPTH {
        let mut next = Vec::new();
        for (holder, previous, state, holder_branch) in level {
            let Ok(links) = state.link_list(holder.clone()).await else {
                continue;
            };
            let previous = match previous {
                Some(previous) => previous.link_list(holder.clone()).await.unwrap_or_default(),
                None => Vec::new(),
            };
            for link in links {
                let earlier = previous
                    .iter()
                    .find(|row| row.repository == link.repository && row.branch == link.branch);
                if earlier.is_some_and(|row| row.signature == link.signature) {
                    continue;
                }
                let branch = link.resolve_branch(holder_branch);
                if !reached.insert((link.repository, branch)) {
                    continue;
                }
                let linked = holder.to_local_link_context(link.repository);
                let pin = link.signature;
                if let Ok(latest) = branch::load_latest_local(linked.clone(), branch).await
                    && latest != pin
                    && let Err(err) = branch::advance_latest(&linked, branch, latest, pin).await
                {
                    lore_debug!("Not advancing the latest of linked branch {branch}: {err}");
                }
                let Ok(pinned) = State::deserialize(linked.clone(), pin).await else {
                    continue;
                };
                let pinned_before = match earlier {
                    Some(row) => State::deserialize(linked.clone(), row.signature).await.ok(),
                    None => None,
                };
                next.push((linked, pinned_before, pinned, branch));
            }
        }
        level = next;
    }
}

/// Whether the remote can answer for the history line of the branch being synced: it holds the
/// branch's latest, the revision being synced to is taken on the branch the instance is on, and the
/// search reads the remote, which `--local` and `--offline` don't.
fn remote_answers_for(branch: &SyncBranchLatest) -> bool {
    !branch.remote_latest.is_zero()
        && branch.target == branch.anchor
        && !matches!(
            execution_context().globals().search_location(),
            ResolveSearchLocation::Local
        )
}

/// The revision the remote numbers `revision_number` on `branch`: it reads the remote latest of
/// `branch` and the remote's revision list at the number, and walks the line from the remote latest
/// where the list doesn't answer. Zero where the remote numbers none, `None` where a request fails,
/// and `Cancelled` where the lookup ends `Cancelled`.
fn remote_numbered(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    revision_number: u64,
) -> impl Future<Output = Result<Option<Hash>, SyncError>> {
    super::resolve_revision_number(repository, branch, revision_number, true, false).map(
        |numbered| {
            absent_unless::<_, _, SyncError>(
                numbered,
                StateError::is_cancelled,
                "asking the remote for the revision by number",
            )
        },
    )
}

/// Whether the branch latest advances to `revision`, numbered `revision_number` on the
/// branch it was created on.
///
/// The latest advances only to a revision numbered above the one the branch stands at,
/// and only where the remote holds that revision at that number: its own tip answers for
/// itself, anything else is asked for ([`remote_numbered`]). It is recorded convergent,
/// which only the remote answers for: a revision named by its whole hash is parsed rather
/// than looked up, so a search that reads no remote — `--local` or `--offline` — advances
/// nothing ([`remote_answers_for`]).
///
/// A remote carried back to an earlier revision leaves a tip numbered at or below the
/// latest, which the branch keeps: the revisions it already tracks are not the remote's
/// to drop.
///
/// Revision numbers order revisions within one branch, so a revision taken on another
/// branch advances nothing, and a divergence numbering two revisions alike leaves them
/// comparing equal. A revision at or below the latest would stand the branch behind the
/// remote it reports convergence with and drop the revisions between.
///
/// A divergent branch keeps the latest it has, the remote's tip included: divergence is
/// what says the branch holds revisions the remote does not, and only a sync given no
/// revision carries those, by merging.
///
/// A lookup of the remote that ends `Cancelled` fails it with `Cancelled`.
async fn revision_advances_branch_latest(
    repository: Arc<RepositoryContext>,
    revision: Hash,
    revision_number: u64,
    branch: &SyncBranchLatest,
) -> Result<bool, SyncError> {
    if branch.diverged || !remote_answers_for(branch) {
        return Ok(false);
    }

    if !branch.local_latest.is_zero() {
        let Ok(state_latest) = State::deserialize(repository.clone(), branch.local_latest).await
        else {
            return Ok(false);
        };
        if revision_number <= state_latest.revision_number() {
            return Ok(false);
        }
    }

    Ok(revision == branch.remote_latest
        || remote_numbered(repository, branch.anchor, revision_number).await? == Some(revision))
}

/// What a sync records for the latest of the branch it syncs.
#[lore_macro::test_pub]
#[derive(Clone, Copy)]
enum LatestRecord {
    /// Nothing.
    Unchanged,
    /// The revision synced to, as the latest, convergent, and as the last synchronized revision
    /// ([`revision_advances_branch_latest`]).
    Advanced,
    /// The divergent latest, the remote latest, in sync with the remote
    /// ([`branch::record_in_sync`]).
    InSync,
    /// The divergent latest, on the remote's history line below the remote latest, convergent
    /// ([`branch::clear_divergent_status`]).
    Convergent,
}

/// What a sync to `revision`, numbered `revision_number`, records for the latest `branch`
/// describes: a sync given a revision, `requested`, advances a convergent latest
/// ([`revision_advances_branch_latest`]), and any sync records the divergent latest in sync or
/// convergent where `revision` is that latest and the remote confirms it on its history line for
/// the branch.
///
/// The remote latest is confirmed by the branch query the sync made. A sync given a revision
/// confirms it only where the remote answers for the branch ([`remote_answers_for`]), and confirms
/// a revision below the remote latest by asking the remote for its number ([`remote_numbered`]). A
/// sync given no revision asks nothing more. A branch point isn't confirmed: it is taken on the
/// branch the branch being synced was created from. A lookup of the remote that ends `Cancelled`
/// fails it with `Cancelled`.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[lore_macro::test_pub]
#[allow(clippy::manual_async_fn)]
fn branch_latest_record(
    repository: Arc<RepositoryContext>,
    revision: Hash,
    revision_number: u64,
    requested: bool,
    branch: SyncBranchLatest,
) -> impl Future<Output = Result<LatestRecord, SyncError>> {
    async move {
        if !branch.diverged {
            let advances = requested
                && revision_advances_branch_latest(repository, revision, revision_number, &branch)
                    .await?;
            return Ok(if advances {
                LatestRecord::Advanced
            } else {
                LatestRecord::Unchanged
            });
        }
        if revision != branch.local_latest
            || branch.remote_latest.is_zero()
            || (requested && !remote_answers_for(&branch))
        {
            return Ok(LatestRecord::Unchanged);
        }
        if revision == branch.remote_latest {
            return Ok(LatestRecord::InSync);
        }
        if requested
            && remote_numbered(repository, branch.anchor, revision_number).await? == Some(revision)
        {
            return Ok(LatestRecord::Convergent);
        }
        Ok(LatestRecord::Unchanged)
    }
}

/// Records `latest`, the divergent local latest of `branch` the sync read, as `record` says: in
/// sync or convergent. Writes nothing for any other record.
async fn store_confirmed_latest(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    latest: Hash,
    record: LatestRecord,
) -> Result<(), SyncError> {
    match record {
        LatestRecord::InSync => branch::record_in_sync(repository, branch, latest, true).await,
        LatestRecord::Convergent => {
            branch::clear_divergent_status(repository.clone(), branch, latest).await
        }
        LatestRecord::Unchanged | LatestRecord::Advanced => Ok(()),
    }
    .forward::<SyncError>("Failed to clear the branch latest status")
}

/// Carries the working tree to the revision, and the view, a sync resolves.
///
/// `repository` is the context the instance holds, and answers for what the working tree stands
/// under. A view change adds the context it is left under — the same instance and stores, one
/// filter with a different view slot — and the two are carried side by side from there: the tree is
/// measured against the view that materialized it and written under the view it is left holding.
/// Everything else here takes the target context, since that is the view the instance keeps once
/// this returns.
///
/// A provider that holds its state in a `State` ([`FilesystemProvider::holds_state`]) holds whole
/// revisions, keeps its local changes itself and holds no files for a layer to be written into,
/// so a sync restricted to a dependency set and one carrying layers are refused there. It resets
/// its local changes itself
/// ([`HoldOptions::reset_local`](crate::fs::filesystem_provider::HoldOptions::reset_local)).
///
/// A cancel of the call stops the sync before it sends the sync target event, in its realize
/// ([`realize_state`]), and at a check once the realize has ended. Where the branches have diverged
/// it stops before the merge and in the merge up to its apply ([`merge::merge_start`]), from which
/// the merge runs with no cancel to its end, and so does the read of the merge's result after it.
/// The task that caches the target state's fragments runs beside the realize and is joined before
/// the realize's result is returned, on every path, a failed or cancelled realize included
/// ([`realize_joining`]). Past the check after the realize, the records that make the sync official
/// run with no cancel ([`no_cancel`]) to their end: each layer, carried in full, the anchor's
/// branch and revision, the modified times, the staged anchor, the view file, and the latest of the
/// branch and of each link it moves. A sync with no change to make records its latest with no
/// cancel too.
///
/// [`FilesystemProvider::holds_state`]: crate::fs::filesystem_provider::FilesystemProvider::holds_state
pub(crate) async fn sync(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    options: SyncOptions,
) -> Result<(), SyncError> {
    if repository.file_system().holds_state() && !options.root_files.is_empty() {
        return Err(hold::refused("restrict a sync to a dependency set").into());
    }
    let repository_current = repository.clone();
    let (repository, view_file) = match sync_load_view(&options).await? {
        Some((view, view_file)) => (
            Arc::new(repository.with_filter_and_remote(
                Arc::new(repository.filter.with_view(view)),
                repository.remote().await,
            )),
            Some(view_file),
        ),
        None => (repository, None),
    };
    let view_change = view_file.is_some();

    let (current_revision, current_branch) = crate::instance::load_current_anchor(&repository)
        .await
        .forward::<SyncError>("Failed to deserialize current revision anchor")?;

    // The branch the instance is on, which the source revision belongs to and
    // which every branch latest below is read for.
    let anchor_branch = if current_branch.is_zero() {
        let repository_metadata = repository::metadata_hash(repository.clone())
            .await
            .forward::<SyncError>("Failed to load repository metadata")?;
        let repository_metadata = repository::metadata(repository.clone(), repository_metadata)
            .await
            .forward::<SyncError>("Failed to load repository metadata")?;
        lore_debug!(
            "Currently not on a branch, default to {} {}",
            repository_metadata.default_branch_name,
            repository_metadata.default_branch
        );
        repository_metadata.default_branch
    } else {
        current_branch
    };
    lore_debug!(
        "Current revision is {} on branch {}",
        current_revision,
        anchor_branch
    );

    let force = execution_context().globals().force();
    let mut location = LoreBranchLocation::Local;

    // Reject a sync that would discard an actually-staged change; dirty-only
    // tracking is carried forward by rebase_staged_anchor below. --force and
    // --reset intentionally discard the staged state instead.
    if !force
        && !options.reset
        && let Some(staged_revision) = crate::instance::load_staged_revision(&repository)
            .await
            .ok()
            .flatten()
        && !staged_revision.is_zero()
    {
        let state_staged =
            state::State::deserialize_staged(repository.clone(), staged_revision, current_revision)
                .await
                .forward::<SyncError>("Failed to deserialize staged state")?;
        if state_staged
            .node_has_staged_children(repository.clone(), crate::node::ROOT_NODE)
            .await
            .forward::<SyncError>("Failed to check staged nodes")?
        {
            return Err(InvalidArguments {
                reason: "Unable to sync when there is a staged state".into(),
            }
            .into());
        }
    }

    // Resolved before anything is read for a branch, since a specifier binding
    // the revision to a branch names the branch being synced to.
    let (requested_revision, requested_branch) = match options.revision.as_ref() {
        Some(revision_string) => {
            let resolved = revision::resolve_in_branch(
                repository.clone(),
                revision_string,
                execution_context().globals().search_location(),
            )
            .await
            .forward::<SyncError>("Failed to find revision")?;
            lore_debug!("Sync resolved revision target is {}", resolved.revision);
            (Some(resolved.revision), Some(resolved.branch))
        }
        None => (None, None),
    };

    // The branch being synced to, which the layer revisions and the resulting
    // anchor follow. It differs from `anchor_branch` only where the revision is
    // taken on another branch.
    let target_branch = requested_branch
        .filter(|branch| !branch.is_zero())
        .unwrap_or(anchor_branch);

    let local_latest = absent_unless::<_, _, SyncError>(
        branch::load_latest(repository.clone(), anchor_branch).await,
        branch::BranchError::is_cancelled,
        "reading the local latest revision",
    )?
    .unwrap_or_default();
    // Unreadable answers for divergent: what is not known to stand in the remote's
    // history is what the divergence handling below exists for.
    let mut local_latest_diverged =
        branch::load_latest_divergent(repository.clone(), anchor_branch)
            .await
            .unwrap_or(true);

    let branch::RemoteLatest {
        latest: remote_latest,
        configured: remote_configured,
        authorized: remote_authorized,
        unauthenticated: remote_unauthenticated,
        ..
    } = branch::resolve_remote_latest(&repository, anchor_branch)
        .await
        .map_err(SyncError::Cancelled)?;
    let remote_latest = remote_latest.unwrap_or_default();
    lore_debug!("Remote latest revision is {remote_latest}");

    let mut revision;
    if let Some(requested_revision) = requested_revision {
        // The branch latest is decided below, once layer matching has settled which
        // revision the sync carries the working tree to.
        revision = requested_revision;
    } else {
        // If there is no revision given, then we determine if the local and remote
        // latest revisions are in line or divergent.
        // - If not divergent (local or remote is a direct descendant of the other), pick the most recent revision
        // - If divergent (local and remote are NOT direct descendant of the other)
        //   - pick the remote if force flag is set
        //   - otherwise pick the local revision if it is ahead of the current revision,
        //   - otherwise pick the remote revision (which will trigger a merge flow)
        //
        // Locally-advanced by another instance: When multiple instances share
        // a mutable store, another instance's commit advances local_latest
        // without any remote involvement. In this case local_latest_diverged
        // is true, remote_latest may be zero (offline) or behind local_latest.
        // The code below handles this correctly:
        // - Offline: falls through to the local_latest.is_zero() check at the bottom
        // - Online: find_branch_point detects linear advancement (local ahead
        //   of remote), picks local_latest with location=Local
        // BranchLatestStatus remains Divergent until the user pushes, which is
        // correct — the divergence is between local and remote.
        lore_debug!("Local latest revision is {local_latest}");

        if !local_latest_diverged && !remote_latest.is_zero() {
            lore_debug!("Local latest is synchronized with remote, pick remote latest as target");
            revision = remote_latest;
            location = LoreBranchLocation::Remote;
        } else if !remote_latest.is_zero() && !local_latest.is_zero() {
            let (_branch_point, remote_history, local_history) =
                history::find_branch_point(repository.clone(), remote_latest, local_latest)
                    .await
                    .forward::<SyncError>(
                        "Unable to resolve history between local and remote branch",
                    )?;

            if !local_history.is_empty() {
                if !remote_history.is_empty() {
                    if force {
                        lore_debug!(
                            "Local and remote branch has diverged, pick remote latest as force flag is set"
                        );
                        revision = remote_latest;
                        location = LoreBranchLocation::Remote;
                    } else if current_revision != local_latest {
                        lore_debug!(
                            "Local and remote branch has diverged, pick local latest as target as it is ahead of current revision"
                        );
                        revision = local_latest;
                        location = LoreBranchLocation::Local;
                    } else {
                        lore_debug!(
                            "Local and remote branch has diverged, pick remote latest as target as current revision is local latest"
                        );
                        revision = remote_latest;
                        location = LoreBranchLocation::Remote;
                    }
                } else if force {
                    lore_debug!(
                        "Local branch ahead of remote and convergent, but pick remote latest as force flag is set"
                    );
                    revision = remote_latest;
                    location = LoreBranchLocation::Remote;
                    local_latest_diverged = false;
                } else {
                    lore_debug!(
                        "Local branch ahead of remote and convergent, pick local latest as target"
                    );
                    revision = local_latest;
                    location = LoreBranchLocation::Local;
                    local_latest_diverged = false;
                }
            } else if !remote_history.is_empty() {
                lore_debug!(
                    "Remote branch is ahead of local and convergent, pick remote latest as target"
                );
                revision = remote_latest;
                location = LoreBranchLocation::Remote;
            } else {
                lore_debug!("Current revision is at local latest, nothing to sync");
                revision = local_latest;
            }
        } else if !local_latest.is_zero() {
            revision = local_latest;
            location = LoreBranchLocation::Local;
        } else if !remote_latest.is_zero() {
            revision = remote_latest;
            location = LoreBranchLocation::Remote;
        } else {
            return Err(SyncError::from(NoRemote));
        }
    }

    let state_current = state::State::deserialize(repository.clone(), current_revision)
        .await
        .forward_with::<SyncError, _>(|| {
            format!("Failed to deserialize state {current_revision}")
        })?;

    let (layers, nearest_revision) = sync_load_layer_list(
        repository.clone(),
        target_branch,
        revision,
        state_current.clone(),
        view_change || options.reset,
    )
    .await?;

    if let Some(main_revision) = nearest_revision
        && main_revision != revision
    {
        lore_debug!("Sync revision target is {main_revision} after layer matching");
        revision = main_revision;
    }

    let remote_url = repository
        .remote()
        .await
        .clone()
        .map_or_default(|remote| remote.remote_url.to_string());

    // Named for the branch the instance is on, which the source revision below
    // belongs to.
    let (branch_name, at_latest) = if anchor_branch.is_zero() {
        (String::default(), false)
    } else if let Ok(metadata) = branch::metadata(repository.clone(), anchor_branch)
        .await
        .inspect_err(|err| lore_debug!("Failed to load branch metadata: {err}"))
    {
        let name = branch::name(&metadata)
            .inspect_err(|err| lore_debug!("Failed to load branch name from metadata: {err}"))
            .unwrap_or_default()
            .to_string();
        let at_latest = (local_latest == revision) || (remote_latest == revision);
        (name, at_latest)
    } else {
        (anchor_branch.to_string(), false)
    };

    let state_target = state::State::deserialize(repository.clone(), revision)
        .await
        .forward_with::<SyncError, _>(|| format!("Failed to deserialize state {revision}"))?;

    let revision = state_target.revision();
    let revision_number = state_target.revision_number();

    // Decided here because layer matching above settles which revision the sync carries
    // the working tree to, and the latest records that one.
    let record = branch_latest_record(
        repository.clone(),
        revision,
        revision_number,
        options.revision.is_some(),
        SyncBranchLatest {
            remote_latest,
            local_latest,
            diverged: local_latest_diverged,
            target: target_branch,
            anchor: anchor_branch,
        },
    )
    .await?;
    if matches!(record, LatestRecord::Advanced) {
        location = LoreBranchLocation::Remote;
    }

    lore_debug!(
        "Target revision is {} -> {} (from {})",
        revision_number,
        revision,
        location,
    );

    check_cancelled()?;
    LoreEvent::RevisionSyncTarget(LoreRevisionSyncTargetEventData {
        remote: remote_url.into(),
        repository: repository.id,
        branch: anchor_branch,
        branch_name: branch_name.into(),
        source_revision: state_current.revision(),
        source_revision_number: state_current.revision_number(),
        target_revision: state_target.revision(),
        target_revision_number: state_target.revision_number(),
        is_latest: at_latest.into(),
        local: (location == LoreBranchLocation::Local).into(),
        remote_available: remote_configured.into(),
        remote_authorized: remote_authorized.into(),
        remote_unauthenticated: remote_unauthenticated.into(),
    })
    .send();

    let moves_branch = requested_branch
        .filter(|branch| !branch.is_zero())
        .is_some_and(|branch| branch != anchor_branch);

    // A view change has work to do at a standing revision, which is the shape of it a user asks
    // for most: the tree is materialized from the same revision through a different view.
    if revision == current_revision && !force && !options.reset && !moves_branch && !view_change {
        // A working tree already at the revision is not the latest recording it.
        if !execution_context().globals().dry_run() {
            let _records = no_cancel();
            if options.revision.is_some() && location == LoreBranchLocation::Remote {
                sync_store_branch_latest(repository.clone(), target_branch, revision).await?;
            } else {
                store_confirmed_latest(&repository, anchor_branch, local_latest, record).await?;
            }
        }
        return Ok(());
    }

    if !layers.is_empty() && repository.file_system().holds_state() {
        return Err(hold::refused("sync layers").into());
    }
    if !force && !options.reset {
        sync_reject_staged_layers(&layers).await?;
    }

    if !state_current.revision().is_zero() && !force {
        // Check if we have diverged and need to resort to a merge flow.
        // Only enter the merge path for implicit (no revision given) syncs;
        // an explicit revision targets a specific point in history and must
        // not trigger divergence resolution.
        if options.revision.is_none()
            && location == LoreBranchLocation::Remote
            && local_latest_diverged
            && absent_unless::<_, _, SyncError>(
                find::try_is_on_history(
                    repository.clone(),
                    state_target.revision(),
                    state_current.revision(),
                    state_current.revision_number(),
                    None,
                )
                .await,
                FindError::is_cancelled,
                "walking the history from the target revision to the current one",
            )? != Some(true)
        {
            if view_change {
                // The merge realizes its result under one view and leaves it staged, so the view
                // change would have to be carried on top of a tree no revision holds.
                return Err(InvalidArguments {
                    reason: "Unable to change the view of a sync that merges a diverged branch"
                        .into(),
                }
                .into());
            }

            check_cancelled()?;
            lore_info!("Remote and local branch have diverged, performing merge",);
            let merge_options = merge::MergeStartOptions {
                message: String::new(),
                link_messages: std::collections::HashMap::new(),
                no_commit: false,
                scope: merge::MergeScope::MainOnly,
                inherit_metadata: crate::metadata::MetadataInherit::default(),
                metadata: crate::metadata::MetadataEntries::default(),
            };
            let revision_staged = Box::pin(merge::merge_start(
                repository.clone(),
                token,
                current_branch,
                merge_options,
            ))
            .await
            .forward::<SyncError>(
                "Synchronizing with local changes failed to merge with remote revision",
            )?;
            let _tail = no_cancel();

            let state_staged = State::deserialize(repository.clone(), revision_staged)
                .await
                .forward_with::<SyncError, _>(|| {
                    format!("Failed to deserialize state {revision_staged}")
                })?;

            LoreEvent::RevisionSyncRevision(LoreRevisionSyncRevisionEventData {
                branch: target_branch,
                revision: state_staged.revision(),
                revision_number: state_staged.revision_number(),
                flag_merge: state_staged.is_merge_or_cherry_pick_or_revert().into(),
                flag_conflict: state_staged.is_conflict().into(),
            })
            .send();

            return Ok(());
        }
    }

    // The walk starts once the prefetched blocks are local, so it doesn't fetch them on demand too
    if repository.prefetch_tree() {
        let _ = state_target.prefetch_tree(repository.clone()).await;
    }

    let cache_repository = repository.clone();
    let cache_state = state_target.clone();
    let state_synced = state_target.clone();
    let state_synced_from = state_current.clone();
    let instance = &repository_current;
    let _tail = with_write_operation::<_, SyncError, _>(instance, token, async |operation| {
        let cache_task = lore_spawn!(async move {
            // Ignore errors during caching
            let _ = cache_state.cache_fragments(cache_repository, false).await;
        });
        realize_joining(
            cache_task,
            Box::pin(realize_state(
                repository_current.clone(),
                repository.clone(),
                operation.clone(),
                state_current,
                state_target,
                options.clone(),
            )),
        )
        .await?;
        check_cancelled()?;
        let tail = no_cancel();

        // Safe to handle error when cache task has finished
        let modified_times = operation.take_modified_times();

        if !layers.is_empty() {
            Box::pin(sync_layers(
                operation.clone(),
                repository_current.clone(),
                repository.clone(),
                token,
                layers,
                options.clone(),
            ))
            .await?;
        }

        if !execution_context().globals().dry_run() {
            // If the target revision is taken on a different branch, update the
            // current branch. This allows sync to transparently switch branches.
            let synced_branch = match requested_branch.filter(|branch| !branch.is_zero()) {
                Some(branch) => branch,
                None => state_synced
                    .revision_metadata(repository.clone())
                    .await
                    .ok()
                    .map(|m| m.branch)
                    .filter(|b| !b.is_zero())
                    .unwrap_or(anchor_branch),
            };
            if synced_branch != anchor_branch {
                // The revision the current branch was created at belongs to the
                // branch it was created from, and the current branch holds it too,
                // so it is no reason on its own to leave. Naming that branch resolves
                // the revision onto it instead, which never reaches here.
                let is_branch_point = branch::metadata(repository.clone(), anchor_branch)
                    .await
                    .ok()
                    .map(|m| branch::stack(&m))
                    .is_some_and(|stack| stack.first().is_some_and(|bp| bp.revision == revision));
                if !is_branch_point {
                    // Warn if another instance has the target branch checked out
                    crate::instance::warn_branch_multiple_instance(&repository, synced_branch)
                        .await;

                    crate::instance::store_current_anchor_branch(&repository, synced_branch)
                        .await
                        .forward::<SyncError>("Failed to serialize current revision anchor")?;
                }
            }
            crate::instance::store_current_anchor(&repository, revision)
                .await
                .forward::<SyncError>("Failed to serialize current revision anchor")?;

            modified_times.store(repository.clone()).await;

            state::rebase_staged_anchor(
                repository.clone(),
                operation.read_operation(),
                revision,
                force && !view_change,
                true,
            )
            .await
            .forward::<SyncError>("Failed to rebase staged anchor")?;

            if let Some(view_file) = view_file {
                sync_store_view(&repository, view_file).await?;
            }

            // Set the local branch LATEST to match remote if we synced to that
            // If we synced to a local revision keep the branch LATEST to not lose
            // any local history when going backwards
            if location == LoreBranchLocation::Remote {
                sync_store_branch_latest(repository.clone(), target_branch, revision).await?;
                Box::pin(advance_link_latests(
                    &repository,
                    state_synced_from.clone(),
                    state_synced.clone(),
                    target_branch,
                ))
                .await;
            }
        }

        Ok(tail)
    })
    .await?;

    if !execution_context().globals().dry_run() {
        store_confirmed_latest(&repository, anchor_branch, local_latest, record).await?;
    }

    LoreEvent::RevisionSyncRevision(LoreRevisionSyncRevisionEventData {
        branch: target_branch,
        revision,
        revision_number,
        flag_merge: 0,
        flag_conflict: 0,
    })
    .send();

    Ok(())
}

/// Boxed version of [`sync`] for cross-crate use.
pub fn sync_boxed(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    options: SyncOptions,
) -> crate::BoxFuture<'_, Result<(), SyncError>> {
    Box::pin(sync(repository, token, options))
}

/// A layer this sync has work for.
struct SyncLayer {
    layer: Layer,
    /// The layer's context under the view the sync leaves the working tree in, opened once and
    /// carried: each one costs its own connection until UCS-19226 lands.
    repository: Arc<RepositoryContext>,
    /// The revision the layer is carried to, which is the one it holds where the view alone moved.
    revision: Hash,
}

/// The layers this sync has work for, and the main repository revision layer matching resolved
/// where it named one other than the revision the instance stands on.
///
/// A layer is unchanged where its revision does not move and the view does not either, and is left
/// out. `carry_unmoved` keeps the ones at a standing revision, for a sync that has work for a mount
/// regardless: a view change materializes the mount through a different view, and a reset measures
/// it against the working tree rather than against another revision.
async fn sync_load_layer_list(
    repository: Arc<RepositoryContext>,
    branch_id: BranchId,
    revision: Hash,
    state_current: Arc<State>,
    carry_unmoved: bool,
) -> Result<(Vec<SyncLayer>, Option<Hash>), SyncError> {
    let mut carried = vec![];
    let mut nearest_revision = None;
    if branch_id.is_zero() {
        // Detached sync - layers are handled separately by the caller
        return Ok((carried, nearest_revision));
    }
    if let Ok(layers) = layer::list_with_context(repository.clone()).await {
        // Check which matching revision to sync to for each layer
        // TODO(mjansson): Task parallelize this for multiple layers
        // TODO(mjansson): Handle multiple nearest matches for main revision
        if !layers.is_empty() {
            lore_info!("Resolving layer revisions");
        }
        for (layer, module) in layers {
            let Ok(layer_latest) = layer::latest_revision(module.clone(), branch_id).await else {
                // No revision on this branch yet (e.g. newly created branch),
                // the layer stays at the revision it holds
                lore_debug!(
                    "Layer {} has no revision on branch, staying at {}",
                    layer.repository,
                    layer.current
                );
                if carry_unmoved {
                    let revision = layer.current;
                    carried.push(SyncLayer {
                        layer,
                        repository: module,
                        revision,
                    });
                }
                continue;
            };
            let revision = nearest_revision.unwrap_or(revision);
            let state_target = State::deserialize(repository.clone(), revision)
                .await
                .forward_with::<SyncError, _>(|| {
                    format!("Failed to deserialize state {revision}")
                })?;
            let (layer_revision, main_revision) = layer::find_revision_match(
                repository.clone(),
                module.clone(),
                branch_id,
                state_target.clone(),
                layer_latest,
                layer.metadata.as_deref(),
            )
            .await
            .forward::<SyncError>("Failed to find a matching revision for a layer")?;

            if main_revision != state_current.revision() {
                if let Some(nearest_revision) = nearest_revision
                    && main_revision != nearest_revision
                {
                    return Err(SyncError::internal(
                        "Layers have diverging matching main repository revisions",
                    ));
                }
                nearest_revision.replace(main_revision);
            }

            lore_debug!(
                "Layer {layer:?} found revision {layer_revision} matching main revision {main_revision}"
            );
            if carry_unmoved || layer_revision != layer.current {
                carried.push(SyncLayer {
                    layer,
                    repository: module,
                    revision: layer_revision,
                });
            }
        }
    }

    Ok((carried, nearest_revision))
}

/// Reject a sync that would discard actually-staged content held by a layer.
///
/// Layer staged pins live in the layer config, not the instance anchor that the
/// check in [`sync`] reads, so a layer-only stage is invisible to it.
///
/// Every layer in `layers` has work in this sync, which is what [`sync_load_layer_list`] answers
/// with, so a staged pin there is one the sync would discard.
async fn sync_reject_staged_layers(layers: &[SyncLayer]) -> Result<(), SyncError> {
    for SyncLayer {
        layer, repository, ..
    } in layers
    {
        let Some(staged) = layer.staged_revision() else {
            continue;
        };

        let state_staged = state::State::deserialize(repository.clone(), staged)
            .await
            .forward::<SyncError>("Failed to deserialize layer staged state")?;
        if state_staged
            .node_has_staged_children(repository.clone(), crate::node::ROOT_NODE)
            .await
            .forward::<SyncError>("Failed to check staged nodes")?
        {
            return Err(InvalidArguments {
                reason: format!(
                    "Unable to sync when layer {} has a staged state",
                    layer.target_path
                ),
            }
            .into());
        }
    }

    Ok(())
}

/// The read side of `layer_repository`, filtering through `filter`.
///
/// The same handle is answered where `layer_repository` already filters through `filter`: a diff
/// tells one view from two by pointer identity on the filter, so a rebuilt handle would leave every
/// mount doing two-view work for a view that has not moved.
fn layer_context_under(
    layer_repository: &Arc<RepositoryContext>,
    filter: &Arc<filter::Filter>,
) -> Arc<RepositoryContext> {
    if Arc::ptr_eq(&layer_repository.filter, filter) {
        return layer_repository.clone();
    }
    Arc::new(layer_repository.to_filter_context(filter.clone()))
}

/// Carries every layer in `layers` to its revision, and to the view `repository_target` holds.
///
/// `repository_current` is the context the working tree stands under, from which each mount's own
/// from-side context is drawn. Each layer is synced within `operation`, the sync's own: an SWFS
/// instance refuses an operation opened inside another (ADR-00036).
async fn sync_layers(
    operation: Arc<InstanceWriteOperationImpl>,
    repository_current: Arc<RepositoryContext>,
    repository_target: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    layers: Vec<SyncLayer>,
    options: SyncOptions,
) -> Result<(), SyncError> {
    let view_moved = !Arc::ptr_eq(&repository_current.filter, &repository_target.filter);
    for SyncLayer {
        layer,
        repository: layer_repository_target,
        revision: layer_revision,
    } in layers
    {
        lore_debug!("Synchronizing layer {layer:?}");
        let mount_path = RelativePath::new_from_initial_path(layer.target_path.as_str())
            .forward::<SyncError>("Invalid layer path configuration")?;
        let source_path = RelativePath::new_from_initial_path(layer.source_path.as_str())
            .forward::<SyncError>("Invalid layer path configuration")?;
        let layer_repository_current =
            layer_context_under(&layer_repository_target, &repository_current.filter);

        // TODO(mjansson): Emit as events
        lore_info!(
            "Sync layer {} in {}",
            layer_repository_target.id,
            mount_path
        );

        let layer_current =
            state::State::deserialize(layer_repository_target.clone(), layer.current)
                .await
                .forward_with::<SyncError, _>(|| {
                    format!("Failed to deserialize state {}", layer.current)
                })?;
        let layer_target =
            state::State::deserialize(layer_repository_target.clone(), layer_revision)
                .await
                .forward_with::<SyncError, _>(|| {
                    format!("Failed to deserialize state {layer_revision}")
                })?;

        lore_info!(
            "Current state         : {} revision {}",
            layer_current.revision(),
            layer_current.revision_number()
        );
        lore_info!(
            "Synchronizing to state: {} revision {}",
            layer_target.revision(),
            layer_target.revision_number()
        );

        // Rebasing a layer that did not move would drop its staged content: a
        // purely staged state has no dirty children, so the rebase finds nothing
        // to carry forward and clears the pin.
        let dry_run = execution_context().globals().dry_run();
        let moved = !dry_run && layer_revision != layer.current;
        let rebases = moved && !layer.staged.is_zero() && layer.staged != layer.current;

        // TODO(mjansson): Sync disjoint layers in parallel
        // Within the sync's own operation: an SWFS instance refuses a second, and a layer is
        // synced through the mount its parent is served from (ADR-00036).
        async {
            Box::pin(layer::sync_in_operation(
                operation.clone(),
                layer_repository_current,
                layer_repository_target.clone(),
                layer_current,
                layer_target,
                mount_path.clone(),
                source_path.clone(),
                options.clone(),
            ))
            .await
            .forward::<SyncError>("Failed to synchornize a layer")?;
            let modified_times = operation.take_modified_times();

            layer::store_layer_current(
                repository_target.clone(),
                token,
                mount_path.as_str(),
                layer.repository,
                layer_revision,
                moved.then_some(Hash::default()),
            )
            .await
            .forward::<SyncError>("Failed to synchornize a layer")?;
            modified_times.store(layer_repository_target.clone()).await;

            if rebases
                && let Some(staged) = state::rebase_staged_state_in(
                    operation.read_operation(),
                    layer_repository_target.clone(),
                    layer.staged,
                    layer_revision,
                    execution_context().globals().force() && !view_moved,
                    true,
                    Some(state::LayerPaths {
                        source: &source_path,
                        mount: &mount_path,
                    }),
                )
                .await
                .forward::<SyncError>("Failed to rebase layer staged state")?
            {
                layer::store_layer_staged(
                    repository_target.clone(),
                    token,
                    mount_path.as_str(),
                    layer.repository,
                    staged,
                )
                .await
                .forward::<SyncError>("Failed to synchornize a layer")?;
            }
            Ok::<(), SyncError>(())
        }
        .await?;
    }

    Ok(())
}

/// Awaits `realize`, then `beside`, a task run alongside it, and answers what `realize` did.
///
/// The task is joined whether or not realizing fails. It holds the repository, and a sync that
/// answered before it ended would leave the repository held once the command completes. It is
/// joined rather than aborted: aborting would end the task but not the fetches it starts, which a
/// dropped join set aborts without waiting for.
#[lore_macro::test_pub]
pub(crate) async fn realize_joining(
    beside: tokio::task::JoinHandle<()>,
    realize: impl Future<Output = Result<(), SyncError>>,
) -> Result<(), SyncError> {
    let realized = realize.await;
    let _ = beside.await;
    realized
}

/// Drops the times an operation collected, for a caller that does not know which revision
/// the operation leaves current.
fn discard_modified_times<T>((result, modified_times): (T, RecordedModifiedTimes)) -> T {
    modified_times.discard();
    result
}

/// Runs `callback` against a filesystem operation that `token` authorizes, returning its result
/// alongside the modified times the operation collected.
///
/// The times are only true once the revision the operation realized is the current one, so a
/// caller that advances the current revision stores them and every other caller discards
/// them.
async fn shim_with_operation<T>(
    repository: &RepositoryContext,
    token: &RepositoryWriteToken,
    callback: impl AsyncFnOnce(Arc<InstanceWriteOperationImpl>) -> T,
) -> Result<(T, RecordedModifiedTimes), SyncError> {
    with_write_operation(repository, token, async |operation| {
        let result = callback(operation.clone()).await;
        Ok((result, operation.take_modified_times()))
    })
    .await
}

#[derive(Clone)]
pub struct SyncVerifyArgs {
    pub changes: Arc<Vec<NodeChange>>,
    pub repository_current: Arc<RepositoryContext>,
    pub operation: Arc<InstanceWriteOperationImpl>,
    pub current: crate::state::NodeMapping,
    pub options: Arc<SyncOptions>,
    /// Whether the verify gives the files it finds holding the incoming content the changes' own
    /// executable bits, once every change has passed. False where a realize that verifies again
    /// follows.
    pub carries_modes: bool,
}

pub async fn sync_verify_filesystem(
    _repository: Arc<RepositoryContext>,
    args: Arc<SyncVerifyArgs>,
) -> Result<crate::fs::realize::VerifiedChanges, SyncError> {
    crate::fs::realize::verify_filesystem_for_changes(args).await
}

#[derive(Default)]
pub struct SyncVerifyStats {
    pub file_conflict: AtomicUsize,
    pub file_retain: AtomicUsize,
    pub file_replace: AtomicUsize,
    /// Set once a change refuses the sync for local modifications, so a check of a deleted
    /// directory's working tree still running stops at the next difference it finds.
    pub refused: AtomicBool,
}

#[derive(Default)]
pub struct SyncCompleteStats {
    pub file_update: AtomicUsize,
    pub file_delete: AtomicUsize,
    pub file_delete_total: AtomicUsize,
    pub file_automerge: AtomicUsize,
    pub file_conflict: AtomicUsize,
    pub bytes_update: AtomicU64,
}

#[derive(Default)]
pub struct SyncRealizeStats {
    pub discovery: DiscoveryStats,
    pub complete: SyncCompleteStats,
    pub kept_renames: KeptRenames,
}

impl SyncRealizeStats {
    /// Sends a progress event with the counts as they stand, in order with the other progress
    /// events of the sync ([`DiscoveryStats::send_progress`]).
    pub fn send_progress(&self) {
        self.discovery.send_progress(|| {
            self.send_progress_event();
        });
    }

    /// Sends a progress event with the counts as they stand, without the order lock
    /// ([`DiscoveryStats::send_progress`] holds it).
    pub(crate) fn send_progress_event(&self) {
        LoreEvent::RevisionSyncProgress(LoreRevisionSyncProgressEventData::new(self)).send();
    }
}

impl AsRef<DiscoveryStats> for SyncRealizeStats {
    fn as_ref(&self) -> &DiscoveryStats {
        &self.discovery
    }
}

/// Renames left undone, which leave their source where it stands: ones the file system refused,
/// and ones that would carry a layer's mount away from where the layer is mounted. Counted, with
/// the first, for one warning.
#[derive(Default)]
pub struct KeptRenames {
    pub count: AtomicUsize,
    pub first: std::sync::OnceLock<KeptRename>,
}

/// A rename [`KeptRenames`] counts: where it is from and to, and why it was left undone.
pub struct KeptRename {
    pub from: RelativePath,
    pub to: RelativePath,
    pub reason: String,
}

impl LoreRevisionSyncProgressEventData {
    /// The counts of `stats` as they stand.
    pub fn new(stats: &SyncRealizeStats) -> Self {
        // Read update totals from discovery stats directly since they are
        // incrementally updated by the producer. This ensures file_update_total
        // and bytes_update_total always reflect the current discovered total,
        // even while the producer is still iterating, preventing the consumer's
        // file_update count from exceeding the reported total.
        Self {
            file_update: stats.complete.file_update.load(Ordering::Relaxed),
            file_update_total: stats.discovery.total_files.load(Ordering::Relaxed) as usize,
            file_delete: stats.complete.file_delete.load(Ordering::Relaxed),
            file_delete_total: stats.complete.file_delete_total.load(Ordering::Relaxed),
            file_automerge: stats.complete.file_automerge.load(Ordering::Relaxed),
            file_conflict: stats.complete.file_conflict.load(Ordering::Relaxed),
            bytes_update: stats.complete.bytes_update.load(Ordering::Relaxed),
            bytes_update_total: stats.discovery.total_bytes.load(Ordering::Relaxed),
            discovery_complete: stats.discovery.complete.load(Ordering::Relaxed) as u8,
        }
    }
}

pub async fn realize_changes(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    changes: Arc<Vec<NodeChange>>,
    state_stage: Option<Arc<State>>,
    dry_run: bool,
    merge_current: Option<Arc<State>>,
    stats: Arc<SyncRealizeStats>,
) -> Result<(), SyncError> {
    shim_with_operation(&repository, token, async |operation| {
        crate::fs::realize::realize_changes(
            repository.clone(),
            operation,
            changes,
            &[],
            None, /* No subtrees */
            state_stage,
            dry_run,
            merge_current.map(crate::fs::realize::MergeCurrent::new),
            Some(&crate::fs::realize::EmptiedDirectories::Excluded),
            false,
            stats,
        )
        .await
    })
    .await
    .map(discard_modified_times)?
}

#[allow(clippy::too_many_arguments)]
pub async fn realize_conflicts(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    state_base: Arc<State>,
    state_from: Arc<State>,
    state_to: Arc<State>,
    state_stage: Option<Arc<State>>,
    conflicts: Arc<Vec<(NodeChange, NodeChange)>>,
    dry_run: bool,
    stats: Arc<SyncRealizeStats>,
    merge_type: MergeType,
) -> Result<(), SyncError> {
    shim_with_operation(&repository, token, async |operation| {
        crate::fs::realize::realize_conflicts(
            repository.clone(),
            operation,
            state_base,
            state_from,
            state_to,
            state_stage,
            conflicts,
            dry_run,
            stats,
            merge_type,
        )
        .await
    })
    .await
    .map(discard_modified_times)?
}

/// Whether the working tree holds any of the copies a conflicted merge left beside `path`.
pub async fn exist_merge_artifacts(
    operation: &InstanceReadOperationImpl,
    path: &RelativePath,
) -> bool {
    for suffix in MERGE_ARTIFACT_SUFFIXES {
        let artifact = path.append_into_buf(suffix).freeze();
        if operation
            .untracked_file_info(&artifact)
            .await
            .is_ok_and(|info| info.is_file())
        {
            return true;
        }
    }
    false
}

/// Removes the copies a conflicted merge left beside `path`.
///
/// Failures are ignored: a copy that cannot be removed is left for the next existence check
/// to find.
pub async fn unlink_merge_artifacts(operation: &InstanceWriteOperationImpl, path: &RelativePath) {
    for suffix in MERGE_ARTIFACT_SUFFIXES {
        let artifact = path.append_into_buf(suffix).freeze();
        lore_trace!("Delete merge artifact file {artifact}");
        let _ = operation.remove(&artifact).await;
    }
}
