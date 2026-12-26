// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The prefetch command: one revision's tree and file content fetched into a local store, to
//! the end, with each item that fails reported to the caller.
//!
//! The command fetches into the store of the instance it is called in, or into the shared store
//! of a remote URL where it is called with one. It runs the warm-up that cloning a virtual
//! instance starts in the background ([`crate::fs::prefetch`]).

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use lore_base::lore_spawn;
use lore_base::types::Hash;
use lore_error_set::prelude::*;
use lore_transport::Connection;
use lore_transport::RepositoryData;
use parking_lot::Mutex;
use serde::Serialize;
use tokio::sync::mpsc;
use tokio::task::JoinError;
use tokio_util::task::AbortOnDropHandle;

use crate::branch;
use crate::errors::*;
use crate::event::LoreErrorDetail;
use crate::event::LoreEvent;
use crate::fs::mount_manager_state::MountManagerState;
use crate::fs::prefetch;
use crate::fs::prefetch::ContentFetched;
use crate::fs::prefetch::ContentFetches;
use crate::fs::prefetch::PartFailure;
use crate::fs::prefetch::PrefetchHost;
use crate::fs::prefetch::ResolveRecorded;
use crate::fs::prefetch::Unmounted;
use crate::fs::prefetch::UnmountedPrefetch;
use crate::fs::prefetch::Warmed;
use crate::fs::prefetch::Watch;
use crate::fs::swfs::prefetch::SwfsPrefetch;
use crate::immutable;
use crate::immutable::ImmutableError;
use crate::instance::InstanceId;
use crate::interface::LoreString;
use crate::layer;
use crate::layer::Layer;
use crate::lore::RepositoryId;
use crate::protocol;
use crate::repository;
use crate::repository::RepositoryConfig;
use crate::repository::RepositoryContext;
use crate::repository::RepositoryContextCreationArgs;
use crate::repository::SharedStoreToUseConfig;
use crate::repository::clone::Walked;
use crate::repository::clone::WarmedTree;
use crate::repository::clone::walk_files;
use crate::repository::prefetch::PrefetchPlan;
use crate::repository::prefetch::Recording;
use crate::repository::prefetch::TreePrefetch;
use crate::repository::prefetch::load_recording;
use crate::repository::prefetch::tree_prefetch_from_env;
use crate::revision;
use crate::revision::ResolveSearchLocation;
use crate::runtime::execution_context;
use crate::shared_store;
use crate::state::State;
use crate::state::StateError;
use crate::store::ImmutableStore;
use crate::store::MutableStore;
use crate::util::path::RelativePath;

#[error_set(clone)]
pub enum PrefetchError {
    Cancelled,
    InvalidArguments,
    InvalidPath,
    NotFound,
    FileNotFound,
    NodeNotFound,
    RevisionNotFound,
    BranchNotFound,
    RepositoryNotFound,
    SharedStoreNotFound,
    AddressNotFound,
    PayloadNotFound,
    Disconnected,
    NotConnected,
    SlowDown,
    NotAuthorized,
    NotAuthenticated,
    Maintenance,
    NoRemote,
    NotSupported,
    Oversized,
    WouldBlock,
}

/// The interval between the progress events of a running prefetch.
#[lore_macro::test_pub]
const PROGRESS_INTERVAL: Duration = Duration::from_secs(1);

/// Failed items a prefetch reports each with its own event. Once more have failed, it says so
/// once ([`LoreEvent::RepositoryPrefetchManyFailed`]) and goes on counting them, so that a
/// prefetch most of whose items fail does not flood its caller with one event for each.
#[lore_macro::test_pub]
const FAILURES_REPORTED_EACH: u64 = 30;

/// Failed items waiting for the task that reports them.
const FAILURES_WAITING: usize = 256;

/// Files of a whole-revision prefetch walked and waiting for a content fetch.
const WALKED_FILES_WAITING: usize = 4096;

/// What a prefetch fetches of its revision.
pub struct PrefetchOptions {
    /// The revision to fetch, as [`revision::resolve_in_branch`] reads one. `None` is the latest
    /// revision on the remote of the instance's current branch, or of the repository's default
    /// branch where there is no instance.
    pub revision: Option<String>,
    /// The access recording whose paths and node blocks are fetched.
    pub recording: Option<String>,
    /// Fetch the content of every file of the revision, as a recording naming each would.
    pub all: bool,
}

/// Data for the event emitted when a prefetch has resolved its revision and starts fetching.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreRepositoryPrefetchBeginEventData {
    /// Identifier of the repository being fetched.
    pub repository: RepositoryId,
    /// Revision being fetched.
    pub revision: Hash,
    /// The access recording whose paths are fetched. Empty where every file is fetched.
    pub recording: LoreString,
}

/// Counts of a prefetch.
#[repr(C)]
#[derive(
    Clone,
    Copy,
    Default,
    PartialEq,
    Serialize,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreRepositoryPrefetchCountData {
    /// Directories read: those a recording names, and those of the tree the prefetch walked.
    pub directories: u64,
    /// Files whose content the prefetch found in the store or fetched into it. A file that
    /// failed to fetch is counted in `failed` alone.
    pub files: u64,
    /// Node blocks of the tree loaded.
    pub blocks: u64,
    /// Recorded paths skipped: absent from the revision, of another kind than recorded,
    /// excluded by the view filter, or below a link the repository may not read. Through an
    /// SWFS instance, also those its working tree leaves absent.
    pub skipped: u64,
    /// Items that failed to fetch.
    pub failed: u64,
    /// Bytes this process fetched from remotes since the prefetch began.
    pub bytes_fetched: u64,
}

/// Data for the event emitted to report the progress of a prefetch. The counts of directories,
/// blocks and skipped paths are complete on the end event alone.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreRepositoryPrefetchProgressEventData {
    /// Current counts.
    pub count: LoreRepositoryPrefetchCountData,
}

/// Data for the event emitted for an item a prefetch fails to fetch with a cause of its own, for
/// the first such items: once more have failed than a prefetch reports one by one, it says so
/// with one event in place of the next and counts the rest. An item that fails for a cause an
/// earlier event carried, as a path below a link that failed to load, is counted and has no
/// event.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreRepositoryPrefetchItemFailedEventData {
    /// The path that failed, relative to the repository root: a file, a link or layer whose
    /// tree was not loaded, or a directory some of whose entries were not read. Empty for a
    /// failure that names no path, which `error` describes: of the tree's node blocks, of the
    /// root directory's entries, of the instance's list of layers, of the store's flush, and
    /// of a task of the prefetch.
    pub path: LoreString,
    /// Why the item failed.
    pub error: LoreErrorDetail,
}

/// Data for the event emitted once, when more items have failed with a cause of their own than
/// a prefetch reports one by one. No event names an item that fails after it: the progress
/// events and the end event count them.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreRepositoryPrefetchManyFailedEventData {
    /// Items that have failed to fetch so far, those with no event of their own included. The
    /// end event carries the final count.
    pub failed: u64,
    /// Failed items that were reported each with its own event.
    pub reported: u64,
}

/// Data for the event emitted when a prefetch ends, whether or not every item was fetched. It
/// follows every begin event, where the prefetch failed or stopped part-way too.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreRepositoryPrefetchEndEventData {
    /// Revision that was fetched.
    pub revision: Hash,
    /// Final counts. Where the prefetch did not run to its end, the files, the failed items and
    /// the bytes fetched are counted up to where it stopped, and the other counts are zero.
    pub count: LoreRepositoryPrefetchCountData,
    /// Non-zero where the prefetch fetched every item it named, apart from the paths it skipped,
    /// and flushed the store. A skipped path, which `count` counts, leaves a prefetch complete.
    /// The store may have evicted some of that content since.
    #[serde(with = "crate::util::serde::u8_as_bool")]
    pub complete: u8,
}

/// How severe a failed item is, highest first, as storage commands rank theirs (`severity` in
/// `lore/src/storage/mod.rs`): a rejected argument, which the caller can fix, then a failure of
/// the store or the remote, then `SlowDown`, which asks for a retry, then a lookup that missed.
#[lore_macro::test_pub]
fn severity(error: &PrefetchError) -> u8 {
    const CALLER_FIXABLE: u8 = 4;
    const INTERNAL: u8 = 3;
    const RETRYABLE: u8 = 2;
    const MISS: u8 = 1;

    if error.is_invalid_arguments() || error.is_oversized() {
        CALLER_FIXABLE
    } else if error.is_slow_down() {
        RETRYABLE
    } else if error.is_address_not_found()
        || error.is_payload_not_found()
        || error.is_not_found()
        || error.is_no_remote()
    {
        MISS
    } else {
        INTERNAL
    }
}

/// One item a prefetch failed to fetch, or several counted together.
pub struct Failed {
    /// The path that failed, relative to the repository root. Empty for a failure that names
    /// none.
    pub path: RelativePath,
    /// Why the item failed. `None` for an item that failed for a cause an earlier failure
    /// carried, as a path below a link whose tree failed to load, or a file of a repository that
    /// has no session: it is counted, and neither reported by itself nor ranked.
    pub error: Option<PrefetchError>,
    /// The items the failure stands for.
    pub count: u64,
}

impl Failed {
    /// The item at `path`, which failed with `error`.
    pub fn new(path: RelativePath, error: PrefetchError) -> Self {
        Self {
            path,
            error: Some(error),
            count: 1,
        }
    }

    /// The recorded path `path`, which failed to resolve.
    pub fn lookup(path: RelativePath, error: StateError) -> Self {
        Self::new(path, forwarded(error, "resolving a recorded path"))
    }

    /// The file at `path`, whose content failed to fetch.
    pub fn content(path: RelativePath, error: ImmutableError) -> Self {
        Self::new(path, forwarded(error, "fetching file content"))
    }

    /// The item at `path`, which failed for a cause an earlier failure carried.
    pub fn repeated(path: RelativePath) -> Self {
        Self {
            path,
            error: None,
            count: 1,
        }
    }

    /// A task of the prefetch that ended with `error` before its work did, `what` naming it.
    pub fn task(what: &str, error: &JoinError) -> Self {
        Self::new(
            RelativePath::default(),
            PrefetchError::internal(format!("{what} task failed: {error}")),
        )
    }

    /// A part of a warm-up that ended before its work did.
    fn part(failure: PartFailure) -> Self {
        let error = match failure {
            PartFailure::Blocks(error) => forwarded(error, "fetching the tree's node blocks"),
            PartFailure::Tree(error) => forwarded(error, "walking the tree"),
        };
        Self::new(RelativePath::default(), error)
    }

    /// `count` node blocks that failed to fetch, as one failure.
    fn blocks(count: u64) -> Self {
        Self {
            path: RelativePath::default(),
            error: Some(PrefetchError::internal(format!(
                "{count} node blocks failed to fetch"
            ))),
            count,
        }
    }
}

/// What a running prefetch has counted, and the failure its command ends with.
#[lore_macro::test_pub]
#[derive(Default)]
struct Tally {
    files: Arc<AtomicU64>,
    failed: AtomicU64,
    /// The highest-severity failure so far ([`severity`]), and the first of those that rank
    /// alike.
    failure: Mutex<Option<PrefetchError>>,
}

impl Tally {
    /// Counts and reports each failed item `failures` receives, until every sender has gone.
    async fn report(self: Arc<Self>, mut failures: mpsc::Receiver<Failed>) {
        let mut reported = 0;
        while let Some(failed) = failures.recv().await {
            self.record(failed, &mut reported);
        }
    }

    /// Counts `failed`, and reports it to the caller where it carries its cause: with its own
    /// event for the first [`FAILURES_REPORTED_EACH`] of those, `reported` counting them, and
    /// with the one event that says more are failing for the next.
    fn record(&self, failed: Failed, reported: &mut u64) {
        let so_far = self.failed.fetch_add(failed.count, Ordering::Relaxed) + failed.count;
        let Some(error) = failed.error else {
            return;
        };
        if *reported < FAILURES_REPORTED_EACH {
            LoreEvent::RepositoryPrefetchItemFailed(LoreRepositoryPrefetchItemFailedEventData {
                path: failed.path.as_str().into(),
                error: LoreErrorDetail::from_error(&error),
            })
            .send();
        } else if *reported == FAILURES_REPORTED_EACH {
            LoreEvent::RepositoryPrefetchManyFailed(LoreRepositoryPrefetchManyFailedEventData {
                failed: so_far,
                reported: FAILURES_REPORTED_EACH,
            })
            .send();
        }
        *reported = reported.saturating_add(1);
        let mut failure = self.failure.lock();
        if failure
            .as_ref()
            .is_none_or(|kept| severity(&error) > severity(kept))
        {
            *failure = Some(error);
        }
    }

    fn count(&self, fetched_before: u64) -> LoreRepositoryPrefetchCountData {
        LoreRepositoryPrefetchCountData {
            files: self.files.load(Ordering::Relaxed),
            failed: self.failed.load(Ordering::Relaxed),
            bytes_fetched: lore_storage::remote_fetch_bytes().saturating_sub(fetched_before),
            ..LoreRepositoryPrefetchCountData::default()
        }
    }
}

/// Where every part of a prefetch sends the items it fails to fetch, and the one task that
/// counts and reports them into `tally` ([`Tally::report`]).
#[lore_macro::test_pub]
struct Failures {
    tally: Arc<Tally>,
    sender: mpsc::Sender<Failed>,
    reporting: AbortOnDropHandle<()>,
}

impl Failures {
    #[lore_macro::test_pub]
    fn start(tally: Arc<Tally>) -> Self {
        let (sender, failures) = mpsc::channel(FAILURES_WAITING);
        let reporting = AbortOnDropHandle::new(lore_spawn!(tally.clone().report(failures)));
        Self {
            tally,
            sender,
            reporting,
        }
    }

    #[lore_macro::test_pub]
    async fn fail(&self, failed: Failed) {
        // The reporting task receives for as long as this lives.
        self.sender.send(failed).await.ok();
    }

    /// What a warm-up sends its failed paths to and counts its fetched files in.
    fn watch(&self) -> Watch {
        Watch {
            failures: self.sender.clone(),
            files: self.tally.files.clone(),
        }
    }

    /// Returns once every failed item sent has been counted and reported. The caller has let
    /// every [`Self::watch`] go: the reporting task ends with the last sender.
    ///
    /// # Errors
    ///
    /// An internal error where the reporting task failed.
    #[lore_macro::test_pub]
    async fn finish(self) -> Result<(), PrefetchError> {
        let Self {
            sender, reporting, ..
        } = self;
        drop(sender);
        reporting.await.map_err(|error| {
            PrefetchError::internal(format!("the task reporting failed items failed: {error}"))
        })
    }
}

/// `error` as a prefetch's, met while doing what `context` says.
#[track_caller]
fn forwarded<E: ErrorSet>(error: E, context: &str) -> PrefetchError {
    match Err::<std::convert::Infallible, E>(error).forward_any::<PrefetchError>(context) {
        Err(error) => error,
        Ok(never) => match never {},
    }
}

/// Sends the end event of a prefetch when dropped, so that a prefetch that fails or stops after
/// its begin event ends for its caller as one that fetched everything does.
struct EndReport {
    revision: Hash,
    tally: Arc<Tally>,
    fetched_before: u64,
    /// What the warm-up counted, once it has ended.
    warmed: LoreRepositoryPrefetchCountData,
    /// Whether the prefetch fetched every item it named, apart from the paths it skipped. Set
    /// once the prefetch has run to its end.
    complete: bool,
}

impl EndReport {
    fn count(&self) -> LoreRepositoryPrefetchCountData {
        LoreRepositoryPrefetchCountData {
            directories: self.warmed.directories,
            blocks: self.warmed.blocks,
            skipped: self.warmed.skipped,
            ..self.tally.count(self.fetched_before)
        }
    }
}

impl Drop for EndReport {
    fn drop(&mut self) {
        LoreEvent::RepositoryPrefetchEnd(LoreRepositoryPrefetchEndEventData {
            revision: self.revision,
            count: self.count(),
            complete: u8::from(self.complete),
        })
        .send();
    }
}

/// Fetches what `options` names of a revision into the store of `repository`, an instance's
/// context, and returns once the prefetch has ended and the store is flushed. The prefetch keeps
/// to the instance's view filter and enters the revision's links. Where an SWFS mount serves the
/// revision at `repository`'s path, a recording's paths resolve as the mount resolves them,
/// across layers too.
///
/// # Errors
///
/// [`PrefetchError`] where the prefetch cannot start, and the highest-severity item failure
/// where any item failed to fetch.
pub async fn prefetch_in_instance(
    repository: Arc<RepositoryContext>,
    options: PrefetchOptions,
) -> Result<(), PrefetchError> {
    let recording = read_recording(&options).await?;
    let revision = match &options.revision {
        Some(revision) => revision.as_str(),
        None => "@latest",
    };
    let revision =
        revision::resolve_in_branch(repository.clone(), revision, ResolveSearchLocation::Remote)
            .await
            .forward_any::<PrefetchError>("resolving the revision to prefetch")?
            .revision;
    run(repository, revision, recording, &options).await
}

/// [`prefetch_in_instance`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub extern "C" fn prefetch_in_instance_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    options: PrefetchOptions,
) -> impl Future<Output = Result<(), PrefetchError>> + Send + 'static {
    prefetch_in_instance(repository, options)
}

/// Fetches what `options` names of a revision of the repository at `repository_url` into the
/// shared store that cloning that URL uses, or the one below `shared_store_path`, creating the
/// store where it does not exist, once the remote has resolved the revision. Returns once the
/// prefetch has ended and the store is flushed.
///
/// # Errors
///
/// [`PrefetchError`] where the prefetch cannot start, with `WouldBlock` where another process
/// holds the store and the call does not wait, and the highest-severity item failure where any
/// item failed to fetch.
pub async fn prefetch_by_url(
    repository_url: &str,
    identity: &str,
    shared_store_path: Option<String>,
    options: PrefetchOptions,
) -> Result<(), PrefetchError> {
    let recording = read_recording(&options).await?;
    let (remote_url, name) = repository::parse_url(repository_url, false)
        .forward_any::<PrefetchError>("parsing the repository URL")?;
    let repository_data = repository::resolve_by_name(&remote_url, &name, identity)
        .await
        .forward_any::<PrefetchError>("resolving the repository")?;
    let remote = protocol::connect(remote_url.as_str(), identity, repository_data.id)
        .await
        .forward_any::<PrefetchError>("connecting to the remote")?;
    // Before the store is made, so that a revision the remote does not hold leaves none behind.
    let revision = revision_on_remote(&remote, &repository_data, &options).await?;

    let config = RepositoryConfig {
        remote_url: Some(remote_url),
        identity: None,
        shared_store_to_use: Some(SharedStoreToUseConfig {
            use_shared_store: Some(true),
            shared_store_path,
        }),
        store: None,
        file: None,
        vfs: None,
        sync: None,
    };
    shared_store::ensure_shared_store_for_repo(&config)
        .await
        .forward_any::<PrefetchError>("creating the shared store")?;
    let (store_path, store) = shared_store::get_shared_store_for_repo(&config)
        .await
        .forward_any::<PrefetchError>("finding the shared store")?
        .ok_or_else(|| PrefetchError::internal("no shared store for the remote"))?;
    let _held = hold_without_waiting(&store_path).await?;
    let (immutable_store, opening) = repository::create_immutable_store_at_path(
        store_path.clone(),
        store.gc_options(crate::store::immutable::ImmutableStoreCreateOptions::none()),
        false,
    )
    .await
    .forward_any::<PrefetchError>("opening the shared store")?;
    let (immutable_store, mutable_store, stores) =
        repository::claim_opened_stores(immutable_store, opening, |immutable_store| {
            repository::create_mutable_store_at_path(store_path, immutable_store)
        })
        .await
        .forward_any::<PrefetchError>("claiming the shared store")?;
    let repository = Arc::new(
        storeless_context(repository_data.id, remote, immutable_store, mutable_store)
            .with_store_hold(stores),
    );
    repository.set_disable_upload(true);
    run(repository, revision, recording, &options).await
}

/// [`prefetch_by_url`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub extern "C" fn prefetch_by_url_stacked_in_debug<'a>(
    repository_url: &'a str,
    identity: &'a str,
    shared_store_path: Option<String>,
    options: PrefetchOptions,
) -> impl Future<Output = Result<(), PrefetchError>> + Send + 'a {
    prefetch_by_url(repository_url, identity, shared_store_path, options)
}

/// A context of the repository `id` on `remote` over the given stores, of no instance.
fn storeless_context(
    id: RepositoryId,
    remote: Arc<Connection>,
    immutable_store: Arc<dyn ImmutableStore>,
    mutable_store: Arc<dyn MutableStore>,
) -> RepositoryContext {
    RepositoryContext::new(RepositoryContextCreationArgs {
        paths: None,
        immutable_store,
        mutable_store,
        id,
        instance_id: InstanceId::default(),
        remote: Ok(remote),
        filter: Arc::default(),
        filesystem_provider: None,
    })
}

/// The revision `options` names in the repository `remote` serves, or the latest of its default
/// branch where `options` names none. Read through stores in memory, as a prefetch by URL
/// resolves its revision before it has a shared store.
async fn revision_on_remote(
    remote: &Arc<Connection>,
    repository_data: &RepositoryData,
    options: &PrefetchOptions,
) -> Result<Hash, PrefetchError> {
    let (immutable_store, mutable_store) =
        repository::create_client_memory_stores()
            .await
            .forward_any::<PrefetchError>("creating stores in memory to resolve the revision")?;
    let repository = Arc::new(storeless_context(
        repository_data.id,
        remote.clone(),
        immutable_store,
        mutable_store,
    ));
    repository.set_disable_upload(true);
    if let Some(revision) = &options.revision {
        let revision = revision::resolve_in_branch(
            repository.clone(),
            revision,
            ResolveSearchLocation::Remote,
        )
        .await
        .forward_any::<PrefetchError>("resolving the revision to prefetch")?
        .revision;
        // A revision named by its hash resolves to that hash whether or not the remote holds it.
        State::deserialize(repository, revision)
            .await
            .forward_any::<PrefetchError>("loading the revision to prefetch")?;
        return Ok(revision);
    }
    let metadata = repository::metadata(repository.clone(), repository_data.metadata)
        .await
        .forward_any::<PrefetchError>("reading the repository's metadata")?;
    branch::load_remote_latest(remote.clone(), repository.id, metadata.default_branch)
        .await
        .forward_any::<PrefetchError>("reading the default branch's latest revision")
}

/// The recording `options` names, read whole. `None` where `options` asks for every file.
async fn read_recording(options: &PrefetchOptions) -> Result<Option<Recording>, PrefetchError> {
    match (&options.recording, options.all) {
        (Some(_), true) => Err(PrefetchError::from(InvalidArguments {
            reason: "a prefetch takes a prefetch file or every file, not both".to_string(),
        })),
        (None, false) => Err(PrefetchError::from(InvalidArguments {
            reason: "a prefetch takes a prefetch file, or every file".to_string(),
        })),
        (None, true) => Ok(None),
        (Some(source), false) => load_recording(source).await.map(Some).map_err(|error| {
            PrefetchError::from(InvalidArguments {
                reason: format!("Prefetch file {source} was not read: {error}"),
            })
        }),
    }
}

/// A hold on the shared store at `store_path` where the call does not wait for a store another
/// process holds, and `WouldBlock` where one holds it. `None` for a call that waits.
async fn hold_without_waiting(
    store_path: &Path,
) -> Result<Option<lore_storage::local::store_lock::StoreGuard>, PrefetchError> {
    if !execution_context().globals().no_block() {
        return Ok(None);
    }
    match repository::try_hold_immutable_store(store_path).await {
        repository::ImmutableStoreHold::Held(held) => Ok(Some(held)),
        repository::ImmutableStoreHold::Busy => Err(PrefetchError::from(WouldBlock)),
        repository::ImmutableStoreHold::Nothing => Ok(None),
    }
}

/// Fetches what `recording` names of `revision`, or every file where `options` asks for that,
/// into the store of `repository`, and reports the prefetch with its events.
///
/// # Errors
///
/// [`PrefetchError`] where the prefetch cannot fetch at all, `Cancelled` where the instance it
/// resolves its paths through unmounts, and the highest-severity item failure where any item
/// failed to fetch.
#[lore_macro::test_pub]
async fn run(
    repository: Arc<RepositoryContext>,
    revision: Hash,
    recording: Option<Recording>,
    options: &PrefetchOptions,
) -> Result<(), PrefetchError> {
    let state = State::deserialize(repository.clone(), revision)
        .await
        .forward_any::<PrefetchError>("loading the revision to prefetch")?;
    LoreEvent::RepositoryPrefetchBegin(LoreRepositoryPrefetchBeginEventData {
        repository: repository.id,
        revision,
        recording: recording
            .as_ref()
            .map_or_default(|recording| recording.source.to_string_lossy().into_owned())
            .as_str()
            .into(),
    })
    .send();
    let fetched_before = lore_storage::remote_fetch_bytes();
    let tally = Arc::new(Tally::default());
    let mut end = EndReport {
        revision,
        tally: tally.clone(),
        fetched_before,
        warmed: LoreRepositoryPrefetchCountData::default(),
        complete: false,
    };
    // A prefetch that cannot reach the remote fetches nothing: fail it here, not once per item.
    immutable::cache_session(&repository)
        .await
        .forward_any::<PrefetchError>("connecting to the remote to prefetch")?;
    // After `end`, so that a prefetch that stops early lets it go first.
    let failures = Failures::start(tally.clone());

    let plan = PrefetchPlan {
        tree: tree_part(tree_prefetch_from_env(), options.all),
        recording,
    };
    let fetching = fetch(&repository, &state, plan, options.all, &failures);
    end.warmed = match reporting_progress(&tally, fetched_before, fetching).await {
        Ok(count) => count,
        Err(error) => {
            // The end event counts every item that failed before the warm-up stopped.
            failures.finish().await.ok();
            return Err(error);
        }
    };

    let flushed = repository
        .flush(execution_context().globals().flush_options())
        .await
        .forward_any::<PrefetchError>("flushing the store after the prefetch");
    if let Err(error) = flushed {
        failures
            .fail(Failed::new(RelativePath::default(), error))
            .await;
    }
    failures.finish().await?;

    let failure = tally.failure.lock().take();
    end.complete = failure.is_none();
    drop(end);
    match failure {
        Some(error) => Err(error).forward_with::<PrefetchError, _>(|| {
            format!(
                "{} prefetch items failed to fetch",
                tally.failed.load(Ordering::Relaxed)
            )
        }),
        None => Ok(()),
    }
}

/// The tree part of a prefetch whose environment asks for `setting`. A prefetch of every file
/// walks the whole view as it fetches file content, so there a setting that walks the tree
/// fetches its blocks without a walk, and the one walk reads them from the store.
#[lore_macro::test_pub]
fn tree_part(setting: TreePrefetch, all: bool) -> TreePrefetch {
    match setting {
        TreePrefetch::Levels(_) | TreePrefetch::View if all => TreePrefetch::Blocks,
        setting => setting,
    }
}

/// Warms what `plan` names of the revision at `state`, then fetches every file of it where `all`
/// asks, with what fails sent to `failures`. Returns the directories and blocks it read and the
/// recorded paths it skipped.
///
/// The warm-up resolves its paths through the SWFS instance at the repository's path where that
/// instance serves the revision, and against the revision's tree alone otherwise. The fetch of
/// every file walks the tree the warm-up read, and the trees links and layers mount besides, so
/// the larger count of the two stands for both.
///
/// # Errors
///
/// As [`warm`].
async fn fetch(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    plan: PrefetchPlan,
    all: bool,
    failures: &Failures,
) -> Result<LoreRepositoryPrefetchCountData, PrefetchError> {
    let mounted = repository
        .path()
        .zip(MountManagerState::mount_manager())
        .and_then(|(path, mounts)| mounts.swfs_interface_at(path))
        .and_then(|mount| mount.prefetch_host_serving(state.revision()));
    let warmed = if let Some(host) = mounted {
        warm(&host, plan, failures, SwfsPrefetch::resolve_recorded).await?
    } else {
        let unmounted = Unmounted::new(repository.clone(), state.clone());
        warm(
            &Arc::new(UnmountedPrefetch(unmounted)),
            plan,
            failures,
            UnmountedPrefetch::resolve_recorded,
        )
        .await?
    };
    let mut count = LoreRepositoryPrefetchCountData {
        directories: warmed.recording.directories + warmed.tree.directories,
        blocks: warmed.blocks.blocks + warmed.tree.blocks,
        skipped: warmed.recording.skipped,
        ..LoreRepositoryPrefetchCountData::default()
    };
    if all {
        let walked = fetch_every_file(repository, state, failures).await;
        count.directories = count.directories.max(walked.directories);
        count.blocks = count.blocks.max(walked.blocks);
    }
    Ok(count)
}

/// Runs `work` to its end, and meanwhile sends a progress event of what `tally` counts each
/// [`PROGRESS_INTERVAL`]. `fetched_before` is the count of bytes fetched from remotes when the
/// prefetch began.
#[lore_macro::test_pub]
async fn reporting_progress<Work: Future>(
    tally: &Tally,
    fetched_before: u64,
    work: Work,
) -> Work::Output {
    let mut work = std::pin::pin!(work);
    let mut due = tokio::time::interval_at(
        tokio::time::Instant::now() + PROGRESS_INTERVAL,
        PROGRESS_INTERVAL,
    );
    due.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            output = &mut work => return output,
            _ = due.tick() => {
                LoreEvent::RepositoryPrefetchProgress(LoreRepositoryPrefetchProgressEventData {
                    count: tally.count(fetched_before),
                })
                .send();
            }
        }
    }
}

/// Runs the warm-up of `plan` on `host` to its end, each recorded path resolved by `resolve`, with
/// what fails sent to `failures`.
///
/// # Errors
///
/// `Cancelled` where an unmount stopped the warm-up, and an internal error where its task failed.
#[lore_macro::test_pub]
async fn warm<H: PrefetchHost>(
    host: &Arc<H>,
    plan: PrefetchPlan,
    failures: &Failures,
    resolve: impl for<'a> ResolveRecorded<'a, H>,
) -> Result<Warmed, PrefetchError> {
    let mut warmed = match prefetch::run(host, plan, failures.watch(), resolve).await {
        Ok(warmed) => warmed,
        Err(stopped) if stopped.is_cancelled() => {
            return Err(PrefetchError::from(Cancelled)).forward::<PrefetchError>(
                "the instance the prefetch resolved its paths through unmounted",
            );
        }
        Err(failed) => {
            return Err(PrefetchError::internal_with_context(
                failed,
                "the prefetch task failed",
            ));
        }
    };
    for failure in warmed.failures.drain(..) {
        failures.fail(Failed::part(failure)).await;
    }
    // The warm-up counts the single node blocks it fails to fetch, and names none.
    if warmed.blocks.failures > 0 {
        failures.fail(Failed::blocks(warmed.blocks.failures)).await;
    }
    Ok(warmed)
}

/// The layers of the instance `repository` is a context of. None for a repository that is no
/// instance, as one reached by URL, and none where the instance has no layer configuration.
///
/// # Errors
///
/// [`PrefetchError`] where the instance's layer configuration cannot be read.
#[lore_macro::test_pub]
async fn instance_layers(repository: &Arc<RepositoryContext>) -> Result<Vec<Layer>, PrefetchError> {
    if repository.dot_dir_path().is_err() {
        return Ok(Vec::new());
    }
    layer::list(repository.clone())
        .await
        .forward_any::<PrefetchError>("reading the instance's layers")
}

/// Fetches the content of every file the view keeps of `state`'s tree and of the trees its links
/// and the instance's layers mount, each through the repository that holds it, as the warm-up
/// of a recording fetches a recorded file's. Layers that cannot be listed are a failed item, and
/// the walk enters none. Returns what the walk of those trees counted.
#[lore_macro::test_pub]
async fn fetch_every_file(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    failures: &Failures,
) -> WarmedTree {
    let layers = match instance_layers(repository).await {
        Ok(layers) => layers,
        Err(error) => {
            failures
                .fail(Failed::new(RelativePath::default(), error))
                .await;
            Vec::new()
        }
    };
    let (files, mut walked) = mpsc::channel::<Walked>(WALKED_FILES_WAITING);
    let walk = AbortOnDropHandle::new(lore_spawn!(walk_files(
        repository.clone(),
        state.clone(),
        layers,
        Arc::new(|| false),
        files,
    )));
    let mut contents: ContentFetches<RelativePath> = ContentFetches::default();
    while let Some(walked) = walked.recv().await {
        let file = match walked {
            Walked::File(file) => file,
            Walked::Failed { path, error } => {
                let error = forwarded(error, "walking a part of the tree");
                failures.fail(Failed::new(path, error)).await;
                continue;
            }
        };
        while contents.full()
            && let Some(done) = contents.next().await
        {
            content_fetched(failures, done).await;
        }
        let started = contents
            .start(&file.repository, file.address, file.path)
            .await;
        match started {
            Ok(()) => {}
            Err((path, Some(error))) => {
                let error = forwarded(error, "connecting to the remote that holds a file");
                failures.fail(Failed::new(path, error)).await;
            }
            Err((path, None)) => failures.fail(Failed::repeated(path)).await,
        }
    }
    while let Some(done) = contents.next().await {
        content_fetched(failures, done).await;
    }
    match walk.await {
        Ok(Ok(walked)) => return walked,
        Ok(Err(error)) => failures.fail(Failed::part(PartFailure::Tree(error))).await,
        Err(error) => failures.fail(Failed::task("the tree walk", &error)).await,
    }
    WarmedTree::default()
}

/// Counts what one content fetch of a walk of every file came to.
async fn content_fetched(
    failures: &Failures,
    fetched: Result<ContentFetched<RelativePath>, JoinError>,
) {
    match fetched {
        Ok(ContentFetched {
            item,
            failure: Some(error),
            ..
        }) => failures.fail(Failed::content(item, *error)).await,
        Ok(_) => {
            failures.tally.files.fetch_add(1, Ordering::Relaxed);
        }
        Err(error) => failures.fail(Failed::task("a content fetch", &error)).await,
    }
}
