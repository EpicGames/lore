// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::cmp::Ordering;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering as AtomicOrdering;

use futures::future::Either;
use lore_base::lore_spawn;
use lore_error_set::prelude::*;
use lore_storage::options::ReadOptions;
use lore_transport::ProtocolError;
use lore_transport::RevisionListIdentifier;
use lore_transport::RevisionListStart;
use serde::Serialize;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use zerocopy::FromBytes;

use crate::branch;
use crate::errors::Cancelled;
use crate::errors::Disconnected;
use crate::errors::Maintenance;
use crate::errors::NotAuthenticated;
use crate::errors::NotAuthorized;
use crate::errors::NotConnected;
use crate::errors::Oversized;
use crate::errors::SlowDown;
use crate::errors::absent_unless;
use crate::errors::absent_unless_refused;
use crate::errors::slowed_or_cancelled;
use crate::event;
use crate::immutable;
use crate::immutable::ImmutableError;
use crate::immutable::ReadFromImmutable;
use crate::interface::LoreString;
use crate::interface::WorkContext;
use crate::lore::Address;
use crate::lore::BranchId;
use crate::lore::Context;
use crate::lore::Hash;
use crate::lore::execution_context;
use crate::lore_debug;
use crate::lore_trace;
use crate::metadata::Metadata;
use crate::metadata::MetadataError;
use crate::repository::RepositoryContext;
use crate::runtime::CancellationCheck;
use crate::runtime::LORE_CONTEXT;
use crate::runtime::check_cancelled;
use crate::state::State;
use crate::state::StateData;
use crate::state::StateError;

pub const DEFAULT_SEARCH_LIMIT: usize = 1000;

#[error_set]
pub enum FindError {
    Cancelled,
    NotAuthenticated,
    NotAuthorized,
    SlowDown,
}

pub enum FindMatchResult {
    Match,
    Continue,
    Abort,
}

/// Walk a branch's history from `revision` until `matcher` accepts a revision.
///
/// A zero `revision` starts from the branch latest, preferring the remote one so
/// a search covers revisions the local store has not seen. An offline or
/// local-only operation takes the local latest alone, since waiting on the
/// connect is the whole cost such an operation asked to avoid. Revisions the
/// local store lacks are read from the remote a page at a time by a
/// [`LinePager`], whose pages cache the metadata of the revisions they list where
/// `with_metadata` is set ([`WithMetadata`]), and read the line no further down than its first
/// revision numbered `floor` or lower, as [`find_down_to`] describes. A zero `floor` suits a walk
/// whose matcher has no such stop.
pub fn find_revision<F>(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    revision: Hash,
    floor: u64,
    with_metadata: bool,
    search_limit: Option<usize>,
    matcher: F,
) -> impl Future<Output = Result<Hash, FindError>>
where
    F: FnMut(Arc<State>, Option<Metadata>) -> FindMatchResult + Send,
{
    if with_metadata {
        Either::Left(find_down_to::<WithMetadata, F, _>(
            repository,
            branch,
            revision,
            floor,
            search_limit,
            paged_metadata,
            matcher,
        ))
    } else {
        Either::Right(find_down_to::<StatesOnly, F, _>(
            repository,
            branch,
            revision,
            floor,
            search_limit,
            no_metadata,
            matcher,
        ))
    }
}

/// [`find_revision`] of the revision numbered `revision_number`, without metadata, for cross-crate
/// use on a per-request path: walks down from `revision` until a state carries that number, and
/// stops at the first state numbered below it.
#[lore_macro::stacked_in_debug]
pub extern "C" fn find_revision_by_number_stacked_in_debug(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    revision: Hash,
    revision_number: u64,
    search_limit: Option<usize>,
) -> impl Future<Output = Result<Hash, FindError>> + Send + 'static {
    find_revision_by_number(repository, branch, revision, revision_number, search_limit)
}

/// The future [`find_revision_by_number_stacked_in_debug`] builds.
fn find_revision_by_number(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    revision: Hash,
    revision_number: u64,
    search_limit: Option<usize>,
) -> impl Future<Output = Result<Hash, FindError>> + Send + 'static {
    find_down_to::<StatesOnly, _, _>(
        repository,
        branch,
        revision,
        revision_number,
        search_limit,
        no_metadata,
        move |state, _metadata| match state.revision_number().cmp(&revision_number) {
            Ordering::Equal => FindMatchResult::Match,
            Ordering::Less => FindMatchResult::Abort,
            Ordering::Greater => FindMatchResult::Continue,
        },
    )
}

/// [`find_revision`], whose pager reads pages down to the line's first revision numbered at or
/// below the floor [`walk_floor`] answers: the higher of `floor` (where the matcher stops the walk
/// at the line's first revision numbered `floor` or lower) and the number of the last revision
/// `search_limit` lets the walk read on a line that skips no revision number. The page of the
/// walk's first revision is read down to `floor`. The matcher is given each revision's metadata
/// as `C` reads it.
///
/// A revision the local store lacks is read with its page by [`LinePager::read_state`]. Where the
/// remote cannot list the page, the pager stops paging and the walk reads each revision on its
/// own; a cancel of the call fails the walk.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
#[inline]
fn find_down_to<C: PageCache, F, M>(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    revision: Hash,
    floor: u64,
    search_limit: Option<usize>,
    read_metadata: M,
    mut matcher: F,
) -> impl Future<Output = Result<Hash, FindError>>
where
    F: FnMut(Arc<State>, Option<Metadata>) -> FindMatchResult + Send,
    M: for<'a> ReadWalkMetadata<'a, C>,
{
    async move {
        let revision = walk_start(&repository, branch, revision).await?;
        lore_debug!("Find start revision {}", revision);
        let mut pager = LinePager::<C>::new(repository, lines_ahead());
        let found = find_on_line(
            &mut pager,
            revision,
            floor,
            search_limit,
            read_metadata,
            &mut matcher,
        )
        .await;
        pager.finish().await;
        found
    }
}

/// The walk of [`find_down_to`] from `revision` back through first parents, each revision read
/// with `pager`: its state as [`LinePager::read_state`] reads it, and its metadata as
/// `read_metadata` reads it, so the walk reads the remote only for what the local store lacks.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn find_on_line<C: PageCache, F, M>(
    pager: &mut LinePager<C>,
    mut revision: Hash,
    floor: u64,
    search_limit: Option<usize>,
    mut read_metadata: M,
    matcher: &mut F,
) -> impl Future<Output = Result<Hash, FindError>> + Send
where
    F: FnMut(Arc<State>, Option<Metadata>) -> FindMatchResult + Send,
    M: for<'a> ReadWalkMetadata<'a, C>,
{
    async move {
        let mut search_count = 0;
        let mut below = u64::MAX;
        let cancellation = CancellationCheck::current();
        while !revision.is_zero() {
            cancellation.check()?;
            search_count += 1;
            if let Some(search_limit) = search_limit
                && search_count > search_limit
            {
                return Err(FindError::internal("search limit reached"));
            }

            let remaining = search_limit
                .filter(|_| below != u64::MAX)
                .map(|limit| (limit - search_count + 1) as u64);
            let bound = walk_floor(below, remaining, floor);
            pager.advance(below, bound).await;
            let state = pager
                .read_state(revision, bound)
                .await
                .forward_any::<FindError>("deserializing state")?;
            let metadata = read_metadata.read(pager, &state, bound).await?;

            match matcher(state.clone(), metadata) {
                FindMatchResult::Continue => {
                    lore_trace!(
                        "Revision {} does not match, continue to parent revision {}",
                        revision,
                        state.parent_self()
                    );
                }
                FindMatchResult::Match => {
                    lore_debug!(
                        "Found matching revision {} after {} iterations",
                        revision,
                        search_count
                    );
                    return Ok(revision);
                }
                FindMatchResult::Abort => {
                    lore_debug!("Revision {} does not match, abort search", revision,);
                    break;
                }
            }

            below = state.revision_number();
            revision = state.parent_self();
        }

        lore_debug!(
            "Found NO matching revision after {} iterations",
            search_count
        );

        // No emit, let caller decide if it is an error or not
        Err(FindError::internal("no revision found"))
    }
}

/// Where a walk of `branch` from `revision` starts: `revision`, or for a zero `revision` the
/// branch latest, preferring the remote one so a search covers revisions the local store has not
/// seen. An offline or local-only operation takes the local latest alone, since waiting on the
/// connect is the whole cost such an operation asked to avoid. A throttled or unreachable remote
/// leaves the local latest.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn walk_start(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    mut revision: Hash,
) -> impl Future<Output = Result<Hash, FindError>> {
    async move {
        if revision.is_zero() {
            if !execution_context().globals().offline_or_local()
                && let Some(remote) = absent_unless::<_, _, FindError>(
                    repository.remote_unless_cancelled().await,
                    ProtocolError::is_cancelled,
                    "connecting to the remote",
                )?
            {
                // A throttled or unreachable remote is what the local fallback below exists for, so
                // it stays a zero latest rather than a failure.
                revision = absent_unless::<_, _, FindError>(
                    branch::load_remote_latest(remote, repository.id, branch).await,
                    branch::BranchError::is_cancelled,
                    "loading the remote branch latest",
                )?
                .unwrap_or_default();
            }
            if revision.is_zero() {
                revision = absent_unless::<_, _, FindError>(
                    branch::load_latest(repository.clone(), branch).await,
                    slowed_or_cancelled,
                    "loading branch latest",
                )?
                .unwrap_or_default();
            }
        }
        Ok(revision)
    }
}

/// The floor a walk passes its [`LinePager`] for its next revision: the higher of `floor`
/// and, where the walk reads at most `remaining` more revisions, the next included,
/// `below - remaining`, the number of the last of them on a line that skips no revision number.
/// `below` is the revision number of the revision read before, or `u64::MAX` before the first,
/// whose page then lists it alone where `remaining` is given. A line that skips numbers lowers the
/// floor at each next revision, as `below` falls faster than `remaining`.
#[lore_macro::test_pub]
pub(crate) fn walk_floor(below: u64, remaining: Option<u64>, floor: u64) -> u64 {
    remaining.map_or(floor, |remaining| {
        floor.max(below.saturating_sub(remaining))
    })
}

/// Whether `ancestor`, numbered `ancestor_number`, is on the history of `revision`: `revision`
/// itself, a revision its first parents lead back to, or the other parent of a merge on that line.
/// A zero `ancestor` precedes every revision.
///
/// The walk stops at the first revision numbered at or below `ancestor_number`, so it reads at most
/// one revision for each revision number between the two, and after `search_limit` revisions where
/// one is given. Its pages read no further down the line than that revision, as [`find_down_to`]
/// describes. It fails where it cannot decide: where a revision cannot be read, `search_limit`
/// is spent, or the walk ends before passing `ancestor_number`.
///
/// The branch module's history-line search walks a line too, but over batches of revision numbers
/// and hashes, which carry no other parent. This walk reads each revision's state for it.
pub async fn try_is_on_history(
    repository: Arc<RepositoryContext>,
    revision: Hash,
    ancestor: Hash,
    ancestor_number: u64,
    search_limit: Option<usize>,
) -> Result<bool, FindError> {
    if ancestor.is_zero() {
        return Ok(true);
    }
    if revision.is_zero() {
        return Ok(false);
    }
    let mut passed = false;
    // The branch names where a zero revision starts, so a walk from `revision` never reads it.
    let found = find_down_to::<StatesOnly, _, _>(
        repository,
        BranchId::default(),
        revision,
        ancestor_number,
        search_limit,
        no_metadata,
        |state, _metadata| {
            if state.revision() == ancestor || state.parent_other() == ancestor {
                FindMatchResult::Match
            } else if state.revision_number() <= ancestor_number {
                passed = true;
                FindMatchResult::Abort
            } else {
                FindMatchResult::Continue
            }
        },
    )
    .await;
    match found {
        Ok(_) => Ok(true),
        Err(_) if passed => Ok(false),
        Err(err) => Err(err),
    }
}

/// Whether `ancestor` is on the history of `revision`, as [`try_is_on_history`] answers it, walked
/// at most [`branch::MAX_DIVERGENT_HISTORY_LENGTH`] revisions. Reads the revision number of
/// `ancestor` itself.
pub async fn try_is_on_recent_history(
    repository: &Arc<RepositoryContext>,
    revision: Hash,
    ancestor: Hash,
) -> Result<bool, FindError> {
    let ancestor_number = if ancestor.is_zero() {
        0
    } else {
        State::deserialize(repository.clone(), ancestor)
            .await
            .forward_any::<FindError>("reading the ancestor's revision number")?
            .revision_number()
    };
    try_is_on_history(
        repository.clone(),
        revision,
        ancestor,
        ancestor_number,
        Some(branch::MAX_DIVERGENT_HISTORY_LENGTH),
    )
    .await
}

/// Where a revision sits against a later revision, `latest`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryPosition {
    /// On the history of `latest`.
    OnHistory,
    /// Holds `latest` on its own history.
    Ahead,
    /// Neither holds the other.
    Diverged,
}

/// Where `revision` sits against `latest`, each way walked as [`try_is_on_recent_history`] walks
/// it. It fails where either walk cannot decide.
pub async fn try_history_position(
    repository: &Arc<RepositoryContext>,
    revision: Hash,
    latest: Hash,
) -> Result<HistoryPosition, FindError> {
    if try_is_on_recent_history(repository, latest, revision).await? {
        return Ok(HistoryPosition::OnHistory);
    }
    if try_is_on_recent_history(repository, revision, latest).await? {
        return Ok(HistoryPosition::Ahead);
    }
    Ok(HistoryPosition::Diverged)
}

/// Find revision in the current branch history which has a matching key-value pair in metadata
pub async fn revision_by_metadata(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    revision: Hash,
    key: &str,
    value: Option<&str>,
) -> Result<Hash, FindError> {
    lore_debug!(
        "Find revision where {} = {}",
        key,
        value.unwrap_or("<None>"),
    );
    find_revision(
        repository.clone(),
        branch,
        revision,
        0,
        true, /* With metadata */
        None,
        |state, metadata| {
            if let Some(metadata) = metadata
                && let Ok(found_value) = metadata.get_string(key)
            {
                if let Some(value) = value {
                    if found_value == value {
                        lore_debug!(
                            "Metadata match {} = {} for revision {}",
                            key,
                            value,
                            state.revision()
                        );
                        return FindMatchResult::Match;
                    }
                    return FindMatchResult::Continue;
                }
                lore_debug!(
                    "Metadata match key = {} for revision {}",
                    key,
                    state.revision()
                );
                return FindMatchResult::Match;
            }
            FindMatchResult::Continue
        },
    )
    .await
}

/// The revision numbered `revision_number` on the line of `branch` from `revision_start` back
/// through first parents, a zero `revision_start` naming the branch latest.
///
/// From the branch latest, on a call that is neither offline nor local-only, the line is walked
/// in the local store first, as [`revision_by_number_local`] walks it, which asks the remote
/// nothing. Where that walk reaches a state the store lacks, the remote's page of the branch's
/// history line that holds the number answers, as [`listed_number`] reads it, and a refusal of
/// the caller there fails the find. Where that walk finds no revision with the number, the find
/// fails at once, and where one of its reads fails other than on a miss, or the call is cancelled,
/// the find fails with that error, without reading the line from the remote. Otherwise the line is
/// walked as [`find_down_to`] walks it, down to the number: from `revision_start`, or from the
/// revision the store lacks where the remote cannot answer.
pub async fn revision_by_number(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    revision_start: Hash,
    revision_number: u64,
) -> Result<Hash, FindError> {
    lore_debug!("Find revision {}", revision_number);
    let mut start = revision_start;
    if revision_start.is_zero()
        && revision_number > 0
        && !execution_context().globals().offline_or_local()
    {
        start = walk_start(&repository, branch, revision_start).await?;
        match revision_by_number_local(&repository, start, revision_number).await? {
            NumberWalk::Found { revision, .. } => return Ok(revision),
            NumberWalk::Absent => return Err(FindError::internal("no revision found")),
            NumberWalk::Missing(missing) => {
                if let Some(revision) =
                    Box::pin(listed_number(&repository, branch, revision_number)).await?
                {
                    return Ok(revision);
                }
                start = missing;
            }
        }
    }
    find_down_to::<StatesOnly, _, _>(
        repository.clone(),
        branch,
        start,
        revision_number,
        None,
        no_metadata,
        |state, _metadata| {
            let state_revision_number = state.revision_number();
            match state_revision_number.cmp(&revision_number) {
                Ordering::Equal => {
                    lore_debug!(
                        "Revision number {} match search number {} for revision {}",
                        state_revision_number,
                        revision_number,
                        state.revision()
                    );
                    FindMatchResult::Match
                }
                Ordering::Less => {
                    lore_debug!(
                        "Revision number {} less than search number {} for revision {}",
                        state_revision_number,
                        revision_number,
                        state.revision()
                    );
                    FindMatchResult::Abort
                }
                Ordering::Greater => {
                    lore_trace!(
                        "Revision number {} greater than search number {} for revision {}",
                        state_revision_number,
                        revision_number,
                        state.revision()
                    );
                    FindMatchResult::Continue
                }
            }
        },
    )
    .await
}

/// The revision the remote's revision list of `branch` holds with `number`, as [`listed_revision`]
/// reads the page holding it, whose states are cached as [`cache_revision_list_states`] caches
/// them. `None` where the repository has no remote, the remote cannot list the page, or the page
/// holds no item labelled `number` that carries its own state with that number. A refusal of the
/// caller and a cancel fail the read. [`revision_by_number`] boxes it: a remote request on a cold
/// path, once a call.
pub(crate) async fn listed_number(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    number: u64,
) -> Result<Option<Hash>, FindError> {
    let listing = {
        let Some(remote) = absent_unless_refused::<_, _, FindError>(
            repository.remote_unless_cancelled().await,
            "connecting to the remote",
        )?
        else {
            return Ok(None);
        };
        let Some(revision_protocol) = absent_unless_refused::<_, _, FindError>(
            remote.revision_unless_cancelled(repository.id).await,
            "connecting to the remote revision service",
        )?
        else {
            return Ok(None);
        };
        revision_protocol
            .revision_list(RevisionListIdentifier { branch, number }.into())
            .await
    };
    let Some(page) =
        absent_unless_refused::<_, _, FindError>(listing, "listing the remote revisions")?
    else {
        return Ok(None);
    };
    cache_revision_list_states(repository.clone(), &page.items).await;
    Ok(listed_revision(&page.items, number)
        .ok()
        .flatten()
        .map(|listed| listed.revision))
}

/// The revision `items`, a page of the remote's revision list, holds with `number`, as the state
/// its item carries records it, where that state is the revision's own ([`verified_state`]): the
/// number and the metadata beside a state are the server's claim. Lore Server labels a number once
/// per page and sends each item's own state. `None` where no item is labelled `number`.
///
/// # Errors
///
/// `Internal` where the item labelled `number` carries no state of its own, or one with another
/// number.
pub fn listed_revision(
    items: &[lore_transport::RevisionItem],
    number: u64,
) -> Result<Option<LineRevision>, FindError> {
    let Some(item) = items.iter().find(|item| item.number == number) else {
        return Ok(None);
    };
    match verified_state(item) {
        Some(state) if state.revision_number == number => {
            Ok(Some(LineRevision::of(item.signature, &state)))
        }
        _ => Err(FindError::internal(format!(
            "the remote listed revision {} as number {number} without a state of its own with \
             that number",
            item.signature
        ))),
    }
}

/// What a walk of a revision's line in the local store finds for a revision number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NumberWalk {
    /// The revision with the number.
    Found {
        /// The revision.
        revision: Hash,
        /// The hash of the revision's metadata, as its state records it.
        metadata: Hash,
    },
    /// No revision on the line has the number: the walk reached a revision numbered below it, or
    /// the end of the line.
    Absent,
    /// The read of this revision's state answered `AddressNotFound` before the walk could tell
    /// whether the line holds the number: the local store lacks the state or, on a context without
    /// strict-local reads, the read failed or found its payload corrupt. With the remote off, a
    /// context that reads from the remote alone ([`RepositoryContext::reading_remote_only`]) reads
    /// nothing, so the walk answers this for any non-zero start.
    Missing(Hash),
}

/// Find the revision numbered `number` on the line from `revision` back through self parents, in
/// the local store alone. The walk stops at the first revision numbered at or below `number`, as
/// [`revision_by_number`] does, and where the line ends or leaves the store. Each step checks for
/// a cancel of the call, which fails the walk as cancelled, then reads one [`pointed_state`], with
/// the options `repository` gives its reads and the remote off. A state the store lacks is
/// [`NumberWalk::Missing`]; any other read error fails the walk, a failed or corrupt read among
/// them on a strict-local context, and so does a blob that is not a revision state.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
pub fn revision_by_number_local(
    repository: &Arc<RepositoryContext>,
    mut revision: Hash,
    number: u64,
) -> impl Future<Output = Result<NumberWalk, FindError>> + '_ {
    async move {
        let options = immutable::read_options_from_repository(repository).no_remote();
        let cancellation = CancellationCheck::current();
        while !revision.is_zero() {
            cancellation.check()?;
            let (revision_number, parent, metadata) =
                match pointed_state(repository, revision, options).await {
                    Ok(Some(state)) => (
                        state.revision_number,
                        state.parent[0],
                        state.metadata_hash(),
                    ),
                    Ok(None) => return Ok(NumberWalk::Missing(revision)),
                    Err(err) => {
                        return Err(err).forward_any_with::<FindError, _>(|| {
                            format!("reading the state of revision {revision}")
                        });
                    }
                };
            match revision_number.cmp(&number) {
                Ordering::Equal => return Ok(NumberWalk::Found { revision, metadata }),
                Ordering::Less => break,
                Ordering::Greater => revision = parent,
            }
        }
        Ok(NumberWalk::Absent)
    }
}

/// The failures of a walk of a line for a test of each revision's metadata: a cancel of the call,
/// and the refusals of the remote and the oversized metadata blob a read reports.
#[error_set]
pub enum MetadataWalkError {
    Cancelled,
    SlowDown,
    Oversized,
    NotAuthenticated,
    NotAuthorized,
    Disconnected,
    NotConnected,
    Maintenance,
}

/// What a walk of a revision's line finds for a test of each revision's metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetadataWalk {
    /// The newest revision the walk read whose metadata passes the test.
    Found {
        /// The revision.
        revision: Hash,
        /// The revision's number, as its state records it.
        number: u64,
        /// The branch the revision's metadata names, zero where it names none.
        branch: BranchId,
    },
    /// No revision the walk read passes the test: the walk reached the end of the line, or read as
    /// many revisions as its depth allows.
    Absent,
    /// The read of this revision's state, or of its metadata, answered `AddressNotFound` before
    /// any revision passed the test.
    Missing(Hash),
}

/// A test of a revision's metadata, which a metadata walk applies to each revision it reads.
pub type MetadataTest<'a> = &'a (dyn Fn(&Metadata) -> bool + Sync);

/// A revision on the line of a metadata walk, with what its state records for the walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineRevision {
    /// The revision.
    pub revision: Hash,
    /// The revision's number.
    pub number: u64,
    /// The revision's first parent, zero at the end of the line.
    pub parent: Hash,
    /// The hash of the revision's metadata, zero where it names none.
    pub metadata: Hash,
}

impl LineRevision {
    /// `revision`, as its state `state` records it.
    pub fn of(revision: Hash, state: &StateData) -> Self {
        Self {
            revision,
            number: state.revision_number,
            parent: state.parent[0],
            metadata: state.metadata_hash(),
        }
    }
}

/// The reads of a metadata walk in the local store alone, each with the options `repository`
/// gives its reads and the remote off: each revision's state ([`LocalReads::read_state`]), then
/// its metadata ([`LocalReads::read_metadata`]).
struct LocalReads<'a> {
    repository: &'a Arc<RepositoryContext>,
    options: ReadOptions,
}

impl LocalReads<'_> {
    /// What the state of `revision` records for the walk, as [`ReadLineState`] describes.
    #[inline]
    fn read_state(
        &mut self,
        revision: Hash,
        _below: u64,
        _left: u64,
    ) -> impl Future<Output = Result<Option<LineRevision>, MetadataWalkError>> + Send + use<> {
        line_revision(self.repository, revision, self.options)
    }

    /// The metadata of `revision`, as [`ReadLineMetadata`] describes.
    #[inline]
    fn read_metadata(
        &mut self,
        revision: LineRevision,
    ) -> impl Future<Output = Result<Metadata, MetadataError>> + Send + use<> {
        Metadata::deserialize_with(
            self.repository.clone(),
            revision.metadata,
            self.options.with_cache(),
        )
    }
}

/// The reads of a metadata walk through the remote, each read with `pager`, whose pages cache the
/// metadata of the revisions they list beside their states ([`WithMetadata`]): each revision's
/// state ([`PagedReads::read_state`]), then its metadata ([`PagedReads::read_metadata`]). The pages
/// are read down to the floor [`walk_floor`] answers for the revisions the walk may still read,
/// `floor` the floor of the revision the walk read last, or of the start whose state the caller
/// read.
struct PagedReads<'p> {
    pager: &'p mut LinePager<WithMetadata>,
    floor: u64,
}

impl PagedReads<'_> {
    /// What the state of `revision` records for the walk, as [`ReadLineState`] describes: read as
    /// [`LinePager::read_paged`] reads it, after [`LinePager::advance`], with pages bounded by
    /// `left` once `below` is known.
    ///
    /// Not an `async fn`, which would hold a second copy of its arguments.
    #[allow(clippy::manual_async_fn)]
    fn read_state(
        &mut self,
        revision: Hash,
        below: u64,
        left: u64,
    ) -> impl Future<Output = Result<Option<LineRevision>, MetadataWalkError>> + Send + '_ {
        async move {
            self.floor = walk_floor(below, (below != u64::MAX).then_some(left), 0);
            self.pager.advance(below, self.floor).await;
            self.pager
                .read_paged(
                    revision,
                    self.floor,
                    move |repository, options| line_revision(repository, revision, options),
                    |read| matches!(read, Ok(None)),
                )
                .await
        }
    }

    /// The metadata of `revision`, as [`ReadLineMetadata`] describes.
    #[inline]
    fn read_metadata(
        &mut self,
        revision: LineRevision,
    ) -> impl Future<Output = Result<Metadata, MetadataError>> + Send + '_ {
        self.pager.read_metadata(
            revision.revision,
            revision.number,
            revision.metadata,
            self.floor,
        )
    }
}

/// A function that reads, through the reads of a metadata walk, what the state of a revision
/// records for the walk: [`LocalReads::read_state`] or [`PagedReads::read_state`]. Each such
/// function is a type of its own, so a walk holds only the futures of its own reads. The read's
/// future is named, and `Send` by this bound, so that the walk's future is `Send` from the bound.
trait ReadLineState<Reads>: Copy {
    /// The future of [`Self::read`].
    type Read: Future<Output = Result<Option<LineRevision>, MetadataWalkError>> + Send;

    /// What the state of `revision` records for the walk, `None` where the store lacks it.
    /// `below` is the revision number of the revision the walk read before it, or `u64::MAX` for
    /// the first, and the walk reads at most `left` more revisions, `revision` included.
    ///
    /// # Errors
    ///
    /// `Cancelled`, a failed or corrupt read, and `Internal` for a blob that is not a revision
    /// state, a blob larger than a state included.
    fn read(self, reads: Reads, revision: Hash, below: u64, left: u64) -> Self::Read;
}

impl<Reads, F, Read> ReadLineState<Reads> for F
where
    F: Fn(Reads, Hash, u64, u64) -> Read + Copy,
    Read: Future<Output = Result<Option<LineRevision>, MetadataWalkError>> + Send,
{
    type Read = Read;

    fn read(self, reads: Reads, revision: Hash, below: u64, left: u64) -> Read {
        self(reads, revision, below, left)
    }
}

/// A function that reads, through the reads of a metadata walk, the metadata of a revision
/// whose state names metadata, after its state: [`LocalReads::read_metadata`] or
/// [`PagedReads::read_metadata`], as [`ReadLineState`] describes.
trait ReadLineMetadata<Reads>: Copy {
    /// The future of [`Self::read`].
    type Read: Future<Output = Result<Metadata, MetadataError>> + Send;

    /// The metadata of `revision`.
    fn read(self, reads: Reads, revision: LineRevision) -> Self::Read;
}

impl<Reads, F, Read> ReadLineMetadata<Reads> for F
where
    F: Fn(Reads, LineRevision) -> Read + Copy,
    Read: Future<Output = Result<Metadata, MetadataError>> + Send,
{
    type Read = Read;

    fn read(self, reads: Reads, revision: LineRevision) -> Read {
        self(reads, revision)
    }
}

/// What the [`pointed_state`] of `revision`, read with `options`, records for a metadata walk,
/// `None` where the store lacks it. A failed read fails as [`state_read_failure`] describes.
#[inline]
fn line_revision(
    repository: &Arc<RepositoryContext>,
    revision: Hash,
    options: ReadOptions,
) -> impl Future<Output = Result<Option<LineRevision>, MetadataWalkError>> + Send + use<> {
    futures::FutureExt::map(
        pointed_state(repository, revision, options),
        move |read| match read {
            Ok(state) => Ok(state.map(|state| LineRevision::of(revision, &state))),
            Err(err) => Err(state_read_failure(err, revision)),
        },
    )
}

/// Where a metadata walk is on its line: the next revision it reads, the revision number of the
/// revision it read before it, `u64::MAX` before the first, and how many more revisions it may
/// read.
struct Cursor {
    revision: Hash,
    below: u64,
    left: u64,
}

impl Cursor {
    /// The cursor of a walk that reads `start` first and at most `depth` revisions, or the whole
    /// line for a `depth` of 0.
    fn at(start: Hash, depth: u32) -> Self {
        Self {
            revision: start,
            below: u64::MAX,
            left: if depth == 0 {
                u64::MAX
            } else {
                u64::from(depth)
            },
        }
    }
}

/// Find the newest revision whose metadata passes `test` on the line from `start` back through
/// first parents, in the local store alone, as [`metadata_walk`] walks it. The walk reads at most
/// `depth` revisions, or the whole line for a `depth` of 0, with the options `repository` gives its
/// reads and the remote off: each revision's state, then its metadata. A state or metadata the
/// store lacks is [`MetadataWalk::Missing`].
pub fn revision_by_metadata_local<'a>(
    repository: &'a Arc<RepositoryContext>,
    start: Hash,
    depth: u32,
    test: MetadataTest<'a>,
) -> impl Future<Output = Result<MetadataWalk, MetadataWalkError>> + 'a {
    let reads = LocalReads {
        repository,
        options: immutable::read_options_from_repository(repository).no_remote(),
    };
    metadata_walk(
        (reads, LocalReads::read_state, LocalReads::read_metadata),
        None,
        Cursor::at(start, depth),
        test,
    )
}

/// Find the newest revision whose metadata passes `test` on the line from `start`, a revision the
/// remote of `repository` holds, back through first parents, as [`paged_walk`] walks it. The walk
/// reads at most `depth` revisions, or the whole line for a `depth` of 0.
#[cfg(feature = "test-util")]
pub fn revision_by_metadata_paged<'a>(
    repository: &'a Arc<RepositoryContext>,
    start: Hash,
    depth: u32,
    test: MetadataTest<'a>,
) -> impl Future<Output = Result<MetadataWalk, MetadataWalkError>> + 'a {
    paged_walk(repository, None, Cursor::at(start, depth), test)
}

/// Find the newest revision whose metadata passes `test` on the line from `start`, whose state the
/// caller has read, back through first parents, as [`paged_walk`] walks it. The walk reads no
/// state of `start`, and reads at most `depth` revisions, `start` included, or the whole line for
/// a `depth` of 0.
pub fn revision_by_metadata_paged_from<'a>(
    repository: &'a Arc<RepositoryContext>,
    start: LineRevision,
    depth: u32,
    test: MetadataTest<'a>,
) -> impl Future<Output = Result<MetadataWalk, MetadataWalkError>> + 'a {
    paged_walk(
        repository,
        Some(start),
        Cursor::at(start.revision, depth),
        test,
    )
}

/// Walks the line through the remote of `repository` from `cursor`, `start` the state of its
/// first revision where the caller read it, as [`metadata_walk`] walks it, each revision read as
/// [`PagedReads`] reads it. The metadata of such a start is read with pages down to the
/// floor of a walk whose revision before it is numbered one above it.
///
/// The walk reads from the local store of `repository` what it holds. A [`LinePager`] reads the
/// states and metadata the store lacks from the remote into it a page at a time, and requests
/// pages ahead of the walk, no further down the line than its depth lets it read, except for the
/// page of a first revision whose state the walk reads itself, which is read whole. The pager's
/// pages have ended when the walk returns.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn paged_walk<'a>(
    repository: &'a Arc<RepositoryContext>,
    start: Option<LineRevision>,
    cursor: Cursor,
    test: MetadataTest<'a>,
) -> impl Future<Output = Result<MetadataWalk, MetadataWalkError>> + 'a {
    async move {
        let mut pager = LinePager::<WithMetadata>::new(repository.clone(), lines_ahead());
        let floor = start.map_or(0, |start| {
            walk_floor(start.number.saturating_add(1), Some(cursor.left), 0)
        });
        let reads = PagedReads {
            pager: &mut pager,
            floor,
        };
        let walk = metadata_walk(
            (reads, PagedReads::read_state, PagedReads::read_metadata),
            start,
            cursor,
            test,
        )
        .await;
        pager.finish().await;
        walk
    }
}

/// Walks the line from `cursor` back through first parents, newest first, and answers the first
/// revision whose metadata passes `test`. `start` is the state of the cursor's revision where the
/// caller read it, which the walk then reads no state of. For each revision, `read_state` reads its
/// state through `reads`, then `read_metadata` its metadata, where the state names any: a revision
/// whose state names no metadata passes no test. A state or metadata the store lacks is
/// [`MetadataWalk::Missing`].
///
/// [`find_on_line`] walks a line through a [`LinePager`] too, but reads each state as an
/// [`Arc<State>`], boxed and allocated per revision, fails as `Internal` on a state the store lacks
/// and on every refusal of the remote but a slow down, and cannot start from a state the caller
/// read. This walk reads each state as a [`StateData`] value, keeps the codes of
/// [`MetadataWalkError`], and answers [`MetadataWalk::Missing`].
///
/// Not an `async fn`, which would hold a second copy of its arguments.
///
/// # Errors
///
/// `Cancelled`, checked before each revision, a failed or corrupt read, an oversized metadata
/// blob, and `Internal` for a parent that is not a revision state, a blob larger than a state
/// included.
#[allow(clippy::manual_async_fn)]
fn metadata_walk<'a, R, S, M>(
    (mut reads, read_state, read_metadata): (R, S, M),
    mut start: Option<LineRevision>,
    mut cursor: Cursor,
    test: MetadataTest<'a>,
) -> impl Future<Output = Result<MetadataWalk, MetadataWalkError>> + Send + 'a
where
    R: Send + 'a,
    S: for<'r> ReadLineState<&'r mut R> + Send + 'a,
    M: for<'r> ReadLineMetadata<&'r mut R> + Send + 'a,
{
    async move {
        let cancellation = CancellationCheck::current();
        loop {
            if cursor.revision.is_zero() || cursor.left == 0 {
                return Ok(MetadataWalk::Absent);
            }
            cancellation.check()?;
            let revision = match start.take() {
                Some(revision) => revision,
                None => match read_state
                    .read(&mut reads, cursor.revision, cursor.below, cursor.left)
                    .await?
                {
                    Some(revision) => revision,
                    None => return Ok(MetadataWalk::Missing(cursor.revision)),
                },
            };
            if !revision.metadata.is_zero() {
                match read_metadata.read(&mut reads, revision).await {
                    Ok(metadata) if test(&metadata) => {
                        return Ok(MetadataWalk::Found {
                            revision: revision.revision,
                            number: revision.number,
                            branch: metadata.get_branch().unwrap_or_default(),
                        });
                    }
                    Ok(_) => {}
                    Err(err) if err.is_address_not_found() => {
                        return Ok(MetadataWalk::Missing(revision.revision));
                    }
                    Err(err) => {
                        return Err(err).forward_any_with::<MetadataWalkError, _>(|| {
                            format!("reading the metadata of revision {}", revision.revision)
                        });
                    }
                }
            }
            cursor = Cursor {
                revision: revision.parent,
                below: revision.number,
                left: cursor.left - 1,
            };
        }
    }
}

/// The error a metadata walk fails with where the read of the state of `revision` fails with
/// `err`: `Internal` for a blob larger than a state, which is not a revision state, and `err`
/// forwarded otherwise.
#[track_caller]
fn state_read_failure(err: ImmutableError, revision: Hash) -> MetadataWalkError {
    if err.is_oversized() {
        return MetadataWalkError::internal_with_context(
            err,
            &format!("the blob revision {revision} names is not a revision state"),
        );
    }
    let Err(err) = Err::<std::convert::Infallible, _>(err)
        .forward_any_with::<MetadataWalkError, _>(|| {
            format!("reading the state of revision {revision}")
        });
    err
}

/// One step of a walk along a line in the local store: the number and first parent of `revision`,
/// from its [`pointed_state`] read with `options` and the remote off. Its error does not name
/// `revision`.
#[inline]
pub(crate) fn local_line_step(
    repository: &Arc<RepositoryContext>,
    revision: Hash,
    options: ReadOptions,
) -> impl Future<Output = Result<Option<(u64, Hash)>, ImmutableError>> + Send {
    futures::FutureExt::map(
        pointed_state(repository, revision, options.no_remote()),
        |read| read.map(|state| state.map(|state| (state.revision_number, state.parent[0]))),
    )
}

/// Why a read of a revision's state found none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateMiss {
    /// The store doesn't hold a blob under the hash, or the hash is zero.
    Missing,
    /// The blob under the hash is not a revision state: its header lacks the state magic.
    NotAState,
}

/// The state of `revision`, read with `options`, or why the store holds none:
/// [`StateMiss::Missing`] where the store answered `AddressNotFound`, and for a zero `revision`,
/// which reads no store, and [`StateMiss::NotAState`] for a blob whose header lacks the state
/// magic. The format version is not checked, so a state a newer client wrote is still read.
#[inline]
pub fn revision_state(
    repository: &Arc<RepositoryContext>,
    revision: Hash,
    options: ReadOptions,
) -> impl Future<Output = Result<Result<StateData, StateMiss>, ImmutableError>> + Send + use<> {
    let zero = revision.is_zero();
    let read = StateData::read_from_immutable(
        repository.clone(),
        Address::zero_context_hash(revision),
        options,
    );
    futures::FutureExt::map(read, move |read| match read {
        Ok(state) if state.has_state_magic() => Ok(Ok(state)),
        Ok(_) if zero => Ok(Err(StateMiss::Missing)),
        Ok(_) => Ok(Err(StateMiss::NotAState)),
        Err(ImmutableError::AddressNotFound(_)) => Ok(Err(StateMiss::Missing)),
        Err(err) => Err(err),
    })
}

/// The [`revision_state`] of a revision that a parent link or a branch's latest names, either of
/// which names a revision state: a blob that is not one fails with an internal error, rather than
/// giving its bytes as a state. `None` where the store doesn't hold the state.
#[inline]
pub(crate) fn pointed_state(
    repository: &Arc<RepositoryContext>,
    revision: Hash,
    options: ReadOptions,
) -> impl Future<Output = Result<Option<StateData>, ImmutableError>> + Send + use<> {
    futures::FutureExt::map(
        revision_state(repository, revision, options),
        |read| match read? {
            Ok(state) => Ok(Some(state)),
            Err(StateMiss::Missing) => Ok(None),
            Err(StateMiss::NotAState) => {
                Err(ImmutableError::internal("the blob is not a revision state"))
            }
        },
    )
}

pub const BATCH_COUNT: usize = 100;

/// The revisions of `batch`, a batch [`batch_load_history`] loaded from `start`, below `start`:
/// without `start`, which the batch lists first. Empty where nothing below `start` was loaded, as
/// at the end of the line.
pub(crate) fn below(batch: &[(u64, Hash)], start: Hash) -> &[(u64, Hash)] {
    match batch.split_first() {
        Some((first, rest)) if first.1 == start => rest,
        _ => batch,
    }
}

/// The line from `revision` back through self parents, newest first, each revision with its
/// number: the revisions the local store holds, up to [`BATCH_COUNT`], each read by a
/// [`local_line_step`], then the remote's page from the revision the local walk stops at, whole.
/// The local walk stops at a revision whose step gives no number and parent: one the store lacks,
/// a failed read, or a blob that is not a revision state. Where the remote cannot list that page,
/// only the revisions the local walk read, and a cancel of the call fails the load. The number of a
/// listed revision is read from its state, as [`line_state`] reads it, and the page's states are
/// cached as [`cache_page_states`] describes.
/// Fails where the page does not continue the line, as [`remote_page`] describes.
pub async fn batch_load_history(
    repository: Arc<RepositoryContext>,
    mut revision: Hash,
) -> Result<Vec<(u64, Hash)>, FindError> {
    let mut history = Vec::with_capacity(BATCH_COUNT);

    while !revision.is_zero()
        && history.len() < BATCH_COUNT
        && let Ok(Some((number, parent))) =
            local_line_step(&repository, revision, ReadOptions::default()).await
    {
        history.push((number, revision));
        revision = parent;
    }

    if revision.is_zero() || history.len() >= BATCH_COUNT {
        return Ok(history);
    }
    // Boxed: a remote request, a cold path once a page, whose future would otherwise make every
    // caller's as large as the page's caching.
    Box::pin(remote_page::<WithMetadata>(
        repository,
        revision,
        None,
        Some(&mut history),
    ))
    .await?;
    Ok(history)
}

/// How many pages a [`LinePager`] keeps requested ahead of its walk, the page the walk is in among
/// them.
#[lore_macro::test_pub]
pub(crate) const PAGES_AHEAD: usize = 4;

/// How many pages of its own, read by hash signature, a walk reads before its [`LinePager`]
/// requests pages ahead of it, so that a walk that ends within a page or two of its start requests
/// none.
const OWN_PAGES_BEFORE_AHEAD: usize = 2;

/// How many walks sharing the permits of [`lines_ahead`] request the pages of their lines ahead at
/// once. The first walks to read [`OWN_PAGES_BEFORE_AHEAD`] pages of their own take the permits.
/// A walk refused one asks again at each next page of its own, and a permit comes free once a walk
/// ends or stops requesting pages ahead.
#[lore_macro::test_pub]
pub(crate) const LINES_AHEAD: usize = 2;

/// The permits that the pagers of one search's walks share, [`LINES_AHEAD`] of them.
#[lore_macro::test_pub]
pub(crate) fn lines_ahead() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(LINES_AHEAD))
}

/// How many revision numbers the remote's page of a branch's history line lists by default,
/// aligned on multiples of it, as [`page_floor`] answers. The remote picks the size of its pages,
/// so this is a guess: where it holds, each page requested ahead takes one request. Where the
/// remote's pages are larger, as Lore Server's are with a larger history step, each request lists
/// the remote's page whole, so a page of `n` revision numbers is listed `n / PAGE_NUMBERS` times.
const PAGE_NUMBERS: u64 = branch::DEFAULT_HISTORY_STEP_SIZE;

/// The lowest revision number of the remote's default page that holds revision number `number`:
/// those pages list the revision numbers above a multiple of [`PAGE_NUMBERS`] up to the next.
fn page_floor(number: u64) -> u64 {
    number.saturating_sub(1) / PAGE_NUMBERS * PAGE_NUMBERS + 1
}

/// What the pages a [`LinePager`] reads cache beside the states of the revisions they list:
/// [`StatesOnly`] or [`WithMetadata`].
#[lore_macro::test_pub]
pub(crate) trait PageCache: Send + Sync + Sized + 'static {
    /// What a page gathers of the revisions it lists on the line, to cache beside their states.
    type Listed: Send;

    /// An empty [`Self::Listed`] for a page of up to `count` items.
    fn listing(count: usize) -> Self::Listed;

    /// Gathers into `listed` what a page caches of a revision of the line it lists, whose state,
    /// checked to be the revision's own as [`line_state`] checks it, names `metadata`.
    fn list(listed: &mut Self::Listed, metadata: Hash);

    /// The addresses of the metadata `listed` gathered, which [`cache_listed`] caches: none where
    /// pages cache no metadata.
    fn addresses(listed: Self::Listed) -> Vec<Address>;
}

/// Caches the metadata at `listed`, which a page gathered ([`PageCache::addresses`]). A page
/// caches it before its states, so a walk that finds a state stored finds it stored too, unless
/// that cache failed. Nothing is read where `listed` is empty.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn cache_listed(
    repository: Arc<RepositoryContext>,
    listed: Vec<Address>,
) -> impl Future<Output = ()> + Send {
    async move {
        let count = listed.len();
        if count > 0
            && let Err(err) = immutable::cache(repository, listed, true).await
        {
            lore_debug!(
                "Caching the metadata of {count} revisions of a page failed; each is read on its \
                 own: {err}"
            );
        }
    }
}

/// Pages cache the states of the revisions they list alone, and the walk reads no metadata
/// ([`no_metadata`]).
#[lore_macro::test_pub]
pub(crate) struct StatesOnly;

impl PageCache for StatesOnly {
    type Listed = ();

    fn listing(_count: usize) {}

    fn list(_listed: &mut (), _metadata: Hash) {}

    fn addresses(_listed: ()) -> Vec<Address> {
        Vec::new()
    }
}

/// Pages also cache the metadata of the revisions they list, the metadata each listed state names,
/// fetched in one cache of the page's metadata addresses, and the walk reads each revision's
/// metadata ([`paged_metadata`]).
#[lore_macro::test_pub]
pub(crate) struct WithMetadata;

impl PageCache for WithMetadata {
    type Listed = Vec<Address>;

    fn listing(count: usize) -> Vec<Address> {
        Vec::with_capacity(count)
    }

    fn list(listed: &mut Vec<Address>, metadata: Hash) {
        listed.push(Address::zero_context_hash(metadata));
    }

    fn addresses(listed: Vec<Address>) -> Vec<Address> {
        listed
    }
}

/// What a walk of [`find_on_line`] reads of each revision's metadata beside its state: a function
/// of the walk's pager, the revision's state and the floor of the pager's pages, [`no_metadata`]
/// or [`paged_metadata`]. Each such function is a type of its own, so a walk holds only the future
/// of the read it makes. The read's future is named, and `Send` by this bound, so that the walk's
/// future is `Send` from the bound rather than from each function's future.
pub(crate) trait ReadWalkMetadata<'a, C: 'a>: Send {
    /// The future of a read.
    type Read: Future<Output = Result<Option<Metadata>, FindError>> + Send + 'a;

    /// Reads the metadata of the revision of `state` with `pager`, its pages down to `floor`.
    fn read(&mut self, pager: &'a mut LinePager<C>, state: &'a State, floor: u64) -> Self::Read;
}

impl<'a, C: 'a, F, R> ReadWalkMetadata<'a, C> for F
where
    F: FnMut(&'a mut LinePager<C>, &'a State, u64) -> R + Send,
    R: Future<Output = Result<Option<Metadata>, FindError>> + Send + 'a,
{
    type Read = R;

    fn read(&mut self, pager: &'a mut LinePager<C>, state: &'a State, floor: u64) -> R {
        self(pager, state, floor)
    }
}

/// The metadata a walk whose pages cache none reads: none.
fn no_metadata(
    _pager: &mut LinePager<StatesOnly>,
    _state: &State,
    _floor: u64,
) -> std::future::Ready<Result<Option<Metadata>, FindError>> {
    std::future::ready(Ok(None))
}

/// The metadata of the revision of `state`, read by `pager` with pages down to `floor`.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn paged_metadata<'a>(
    pager: &'a mut LinePager<WithMetadata>,
    state: &'a State,
    floor: u64,
) -> impl Future<Output = Result<Option<Metadata>, FindError>> + Send + 'a {
    async move {
        pager
            .read_metadata(
                state.revision(),
                state.revision_number(),
                state.metadata_hash(),
                floor,
            )
            .await
            .map(Some)
            .forward_any::<FindError>("deserializing metadata")
    }
}

/// Reads the history line a walk follows back through first parents from the remote into the
/// local store a page at a time, so that the walk reads a page per request rather than a revision,
/// and on a long line, requests [`PAGES_AHEAD`] pages at once.
///
/// The walk asks for each revision before it reads it, as [`Self::page_in`] describes, or reads it
/// with [`Self::read_state`], which asks only where the local store lacks it. A revision
/// the store lacks is read with its page, by hash signature. Once the walk has read
/// [`OWN_PAGES_BEFORE_AHEAD`] such pages, and the pager holds one of the permits its search shares
/// between its pagers, it also requests the pages below, as [`PagesAhead`] describes. A pager
/// without a permit asks for one again at its walk's next page of its own.
///
/// The pages cache what `C` caches beside the states of the revisions they list.
///
/// [`Self::finish`] stops the pages requested and waits for their tasks. Dropped, a pager stops
/// them too, and detaches their tasks. Each task ends as [`LineAhead`] describes: a request it has
/// sent runs to its answer, and no write to the local store is cut part way.
///
/// A cancel of the call reaches a page's task through the waits of its work that give way to a
/// cancel, and reaches the walk at the walk's own check, after which the walk stops its pages.
/// Until then, a page's task that was caching metadata when the call was cancelled goes on to
/// write the states the remote listed, as the cache swallows the cancel: after a cancel of the
/// call, each page task in flight can still write one page of states, about a hundred writes to
/// the local store where the remote's pages hold the default hundred revisions and up to a whole
/// remote page where they hold more, each a copy the remote holds, which can be evicted.
#[lore_macro::test_pub]
pub(crate) struct LinePager<C = StatesOnly> {
    repository: Arc<RepositoryContext>,
    lines_ahead: Arc<Semaphore>,
    /// Whether the remote lists pages: once it lists none, the walk reads each revision on its own.
    paging: bool,
    own_pages: usize,
    /// The lowest revision number a page the pager read listed, `u64::MAX` before its first.
    lowest_listed: u64,
    /// Whether the walk has read on its own the metadata of a revision whose page the pager read.
    metadata_missed: bool,
    ahead: Ahead,
    cache: std::marker::PhantomData<fn() -> C>,
}

/// Whether a [`LinePager`] requests pages ahead of its walk.
enum Ahead {
    /// Not yet: the walk has read too few pages of its own, or the pager has no permit.
    NotYet,
    /// Requesting: the pages requested and not retired.
    On(PagesAhead),
    /// Never again for this walk: the metadata naming the branch of its line could not be read,
    /// the pages requested were ended as [`PagesAhead`] describes, the remote lists no pages, or
    /// the walk has finished.
    Off,
}

/// The pages of a walk's line requested ahead of it, newest first, by revision number on the
/// branch its revisions were created on, as their metadata records it. A revision number at or
/// below that of the branch's branch point names the revision of the branch it was created from,
/// so the branch's revision numbers name every revision of the line. Not every number names one:
/// a merged revision is numbered one above the higher of its parents, so the line skips the
/// numbers between it and a first parent numbered below its other parent. A remote may answer a
/// skipped number with the page holding the line's nearest revision below it, or list no page
/// from it. The first page is requested from the revision number below the
/// walk's last page of its own, and each after it from the highest revision number of the
/// remote's default page below, as [`page_floor`] answers. Each page reads the line down to the
/// next page, however the remote sizes and aligns its pages, as [`page_by_number`] describes.
///
/// A page the walk has read below is retired, and the next requested, so the pages requested run
/// [`PAGES_AHEAD`] ahead of the walk ([`Self::pass`]). A retired page's task ends as [`LineAhead`]
/// describes, and [`Self::end`] waits for it. A page retired with a request in flight keeps that
/// request until the remote answers it, the transport's retries of it included until the line is
/// stopped, and sends no other, so the line can have more requests in flight than [`PAGES_AHEAD`]:
/// one more for each page the walk read past within the time the remote takes to answer a request,
/// retries included. A revision the store lacks is waited for in the pages in the order requested,
/// up to a page that lists nothing, which is removed ([`Self::wait_for`]). Where none of them holds
/// it, the walk reads its page by hash signature, which retires the pages it covers. The pages go
/// on where that page's revisions are numbered below the number a page that listed nothing was
/// requested from, so the line skips that number, or where [`Self::held`] holds. Otherwise the
/// pages are ended, as where the remote's line of the branch isn't the walk's, or the remote lists
/// no pages by number.
struct PagesAhead {
    /// What the pager shares with the tasks of its pages.
    line: Arc<LineAhead>,
    /// The revision number to request the next page from.
    next: u64,
    /// The pages requested and neither retired nor removed, newest first, each with the revision
    /// number it was requested from.
    pages: VecDeque<(u64, PageAhead)>,
    /// Whether, since the walk last read a page of its own, a page the walk read below listed any
    /// of the line, or a page waited for held the revision the walk lacked.
    held: bool,
    /// The tasks of the pages retired while they were in flight, not yet seen to have ended.
    retiring: Vec<JoinHandle<Option<u64>>>,
}

/// Dropped, the pages ahead are stopped, so the tasks a dropped [`JoinHandle`] detaches end as
/// [`LineAhead`] describes.
impl Drop for PagesAhead {
    fn drop(&mut self) {
        self.line.stop();
    }
}

/// What one walk's [`PagesAhead`] and the tasks of its pages share, one for each walk that
/// requests pages ahead: the context the tasks run under, the branch whose revision numbers name
/// the pages, the pages retired, and the search's permit for the line, released once the pager and
/// every task of its pages have let it go.
///
/// A page is retired once its revision numbers down to the next page are all at or above
/// `retired_down_to`. Every page is retired once the line is stopped, which cancels the
/// cancellation of the [`WorkContext`] the tasks run under. A page's task reads both before each
/// request for a page, after a request that failed, before it caches what [`PageCache`] caches
/// beside the page's states, and before each state it writes to the local store, and once its page
/// is retired, ends at the next of these as not fetched. A request it has sent runs to its answer, and a cache or write it has
/// started is never cut part way. Once the line is stopped, the waits of the task's work that give
/// way to a cancel of the call give way too, and the task ends there as not fetched: the
/// transport's waits before it sends a request again, as where the remote asked it to slow down or
/// the connection was lost, and such waits in the cache or write it has started.
struct LineAhead {
    /// The context the tasks of the line's pages run under.
    work: Arc<WorkContext>,
    branch: BranchId,
    retired_down_to: AtomicU64,
    _permit: OwnedSemaphorePermit,
}

impl LineAhead {
    /// The line of `branch`, with no page retired, holding `permit`, whose pages' tasks run as work
    /// of the current call.
    fn new(branch: BranchId, permit: OwnedSemaphorePermit) -> Self {
        Self {
            work: WorkContext::of_current(),
            branch,
            retired_down_to: AtomicU64::new(u64::MAX),
            _permit: permit,
        }
    }

    /// Spawns `page`, the task of a page of the line, under the line's context.
    fn spawn(
        &self,
        page: impl Future<Output = Option<u64>> + Send + 'static,
    ) -> JoinHandle<Option<u64>> {
        LORE_CONTEXT.sync_scope(self.work.clone(), || lore_spawn!(page))
    }

    /// Retires every page whose revision numbers down to the next page are all `bottom` or
    /// higher.
    fn retire_down_to(&self, bottom: u64) {
        self.retired_down_to
            .fetch_min(bottom, AtomicOrdering::Relaxed);
    }

    /// Stops the line: retires every page, and cancels the work of the pages' tasks.
    fn stop(&self) {
        self.work.cancellation().cancel();
    }

    /// Whether the page whose revision numbers down to the next page are `bottom` or higher is
    /// retired.
    fn retired(&self, bottom: u64) -> bool {
        bottom >= self.retired_down_to.load(AtomicOrdering::Relaxed)
            || self.work.cancellation().is_cancelled_itself()
    }
}

/// A page requested ahead of a walk. Each page holds the handle of its own task, which detaches the
/// task where dropped. The tasks are not in a
/// [`DetachingJoinSet`](lore_base::runtime::DetachingJoinSet): the walk takes its pages in the
/// order it asked for them, and a join set allocates per task. A task can be awaited only once, so
/// the page keeps the task's answer once waited for.
enum PageAhead {
    /// The task, which answers the lowest revision number the page listed of the line, if any.
    Requested(JoinHandle<Option<u64>>),
    /// The lowest revision number the page listed of the line, none where it listed none.
    Answered(Option<u64>),
}

impl PageAhead {
    /// Waits for the page, and answers the lowest revision number it listed of the line, none
    /// where it listed none or was retired before it listed the line whole.
    async fn listed(&mut self) -> Option<u64> {
        if let Self::Requested(task) = self {
            *self = Self::Answered(task.await.ok().flatten());
        }
        match self {
            Self::Answered(listed) => *listed,
            Self::Requested(_) => None,
        }
    }

    /// Takes the task of a page still in flight, leaving the page answered as listing none.
    fn take_in_flight(&mut self) -> Option<JoinHandle<Option<u64>>> {
        match std::mem::replace(self, Self::Answered(None)) {
            Self::Requested(task) if !task.is_finished() => Some(task),
            page => {
                *self = page;
                None
            }
        }
    }
}

/// What waiting for the pages requested ahead found for a revision the local store lacks.
enum Waited {
    /// A page held the revision.
    Held,
    /// The page requested from this revision number listed none of the line. The other pages are
    /// still requested.
    ListedNothing(u64),
    /// No page requested holds the revision.
    NotHeld,
}

impl<C: PageCache> LinePager<C> {
    /// A pager for one walk of a search, whose pagers share the permits of `lines_ahead`.
    #[lore_macro::test_pub]
    pub(crate) fn new(repository: Arc<RepositoryContext>, lines_ahead: Arc<Semaphore>) -> Self {
        Self {
            repository,
            lines_ahead,
            paging: true,
            own_pages: 0,
            lowest_listed: u64::MAX,
            metadata_missed: false,
            ahead: Ahead::NotYet,
            cache: std::marker::PhantomData,
        }
    }

    /// Whether the remote lists pages, so that the walk asks for each revision before it reads it.
    #[lore_macro::test_pub]
    pub(crate) fn paging(&self) -> bool {
        self.paging
    }

    /// Makes the local store hold the state of `revision`, the next revision the walk reads, where
    /// the remote lists it: [`Self::advance`], then, where the store lacks the state,
    /// [`Self::fetch`]. `below` is the revision number of the revision the walk read before it, or
    /// `u64::MAX` for the first. Fails where the call itself is cancelled while the remote lists
    /// the page, as [`Self::fetch`] describes.
    ///
    /// Not an `async fn`, which would hold a second copy of its arguments.
    #[lore_macro::test_pub]
    #[allow(clippy::manual_async_fn)]
    pub(crate) fn page_in(
        &mut self,
        revision: Hash,
        below: u64,
        floor: u64,
    ) -> impl Future<Output = Result<(), Cancelled>> + Send + '_ {
        async move {
            if !self.paging {
                return Ok(());
            }
            self.advance(below, floor).await;
            if stored_local(&self.repository, revision).await {
                return Ok(());
            }
            self.fetch(revision, floor).await
        }
    }

    /// The state of `revision`, the next revision the walk reads, as [`State::deserialize`] reads
    /// it, read as [`Self::read_paged`] reads it, where `NotFound` is the miss: a local payload
    /// that fails to read is repaired from the remote. Fails as cancelled where [`Self::fetch`]
    /// does.
    #[inline]
    pub(crate) fn read_state(
        &mut self,
        revision: Hash,
        floor: u64,
    ) -> impl Future<Output = Result<Arc<State>, StateError>> + Send + '_ {
        self.read_paged(
            revision,
            floor,
            move |repository, options| {
                State::deserialize_with(repository.clone(), revision, options)
            },
            |read| matches!(read, Err(StateError::NotFound(_))),
        )
    }

    /// What `read` reads of `revision`, the next revision the walk reads, from the local store,
    /// and where `missed` finds the store lacks it, read once more after [`Self::fetch`] has read
    /// its page down to `floor`. A line the store holds costs the local read alone. Where the pager
    /// does not page, and where the local read fails other than on a miss, `read` reads with the
    /// options the repository gives its reads, the remote included. Fails as cancelled where
    /// [`Self::fetch`] does.
    ///
    /// Not an `async fn`, which would hold a second copy of its arguments.
    #[allow(clippy::manual_async_fn)]
    pub(crate) fn read_paged<T, E, Reading, Read, Missed>(
        &mut self,
        revision: Hash,
        floor: u64,
        read: Read,
        missed: Missed,
    ) -> impl Future<Output = Result<T, E>> + Send + '_
    where
        Read: Fn(&Arc<RepositoryContext>, ReadOptions) -> Reading + Send + 'static,
        Reading: Future<Output = Result<T, E>> + Send,
        Missed: Fn(&Result<T, E>) -> bool + Send + 'static,
        T: Send,
        E: From<Cancelled> + Send,
    {
        async move {
            if self.paging {
                let local = immutable::read_options_from_repository(&self.repository).no_remote();
                let fetch = match read(&self.repository, local).await {
                    local if missed(&local) => true,
                    Ok(value) => return Ok(value),
                    Err(_) => false,
                };
                if fetch {
                    self.fetch(revision, floor).await?;
                }
            }
            let options = immutable::read_options_from_repository(&self.repository);
            read(&self.repository, options).await
        }
    }

    /// The metadata blob `metadata` of `revision`, numbered `number`, read from the local store,
    /// and where the store lacks it, read once more after [`Self::fetch`] has read the page of
    /// `revision` down to `floor`. Where the revision is numbered at or above the lowest revision
    /// number a page the pager read listed, the walk has read its page, as the walk reads its line
    /// down through first parents, so a miss there reads the metadata on its own rather than the
    /// page again. The first such miss of a walk is logged. Where the pager does not page, where
    /// the local read fails other than on a miss, and after a miss, the metadata is read as
    /// [`Metadata::deserialize`] reads it, which repairs a local payload from the remote. Fails as
    /// cancelled where [`Self::fetch`] does.
    ///
    /// Not an `async fn`, which would hold a second copy of its arguments.
    #[allow(clippy::manual_async_fn)]
    pub(crate) fn read_metadata(
        &mut self,
        revision: Hash,
        number: u64,
        metadata: Hash,
        floor: u64,
    ) -> impl Future<Output = Result<Metadata, MetadataError>> + Send + '_ {
        async move {
            if !self.paging {
                return Metadata::deserialize(self.repository.clone(), metadata).await;
            }
            let local = immutable::read_options_from_repository(&self.repository).no_remote();
            match Metadata::read_with(self.repository.clone(), metadata, local).await {
                Ok(read) => read,
                Err(ImmutableError::AddressNotFound(_)) => {
                    if number < self.lowest_listed {
                        self.fetch(revision, floor).await?;
                    } else if !self.metadata_missed {
                        self.metadata_missed = true;
                        lore_debug!(
                            "The metadata {metadata} of revision {revision} is not stored though \
                             its page was read; reading such metadata on its own"
                        );
                    }
                    Metadata::deserialize(self.repository.clone(), metadata).await
                }
                Err(_) => Metadata::deserialize(self.repository.clone(), metadata).await,
            }
        }
    }

    /// The step of a walk at each revision, which reads no store: retires the pages requested
    /// ahead that the walk has read below, `below` the revision number of the revision it read
    /// last, and requests the next down to `floor`, so the pages requested run ahead of the walk.
    pub(crate) async fn advance(&mut self, below: u64, floor: u64) {
        if let Ahead::On(ahead) = &mut self.ahead {
            ahead.pass(below, &mut self.lowest_listed).await;
            ahead.request::<C>(&self.repository, floor);
        }
    }

    /// Reads the page holding `revision`, which the walk found the local store lacks, with its
    /// state or what `C` caches beside it: the pager waits for the pages requested ahead, in order,
    /// and where none of them holds the revision, reads its page by hash signature, a remote
    /// request on a cold path, once a page, so its future is boxed.
    ///
    /// The pages are read only down to the line's first revision numbered `floor` or lower, and
    /// cache the states of the revisions they list, and what `C` caches beside them: the remote
    /// answers a page whole, so the bound saves no request, but keeps the walk from storing what
    /// it won't read. Once the remote lists no page by hash signature, as where the repository has
    /// no remote, such as on a server, or the remote lists nothing, the pager stops paging, and the
    /// walk reads each revision on its own. A listing the remote answers as cancelled stops paging
    /// too, and fails where the call itself has been cancelled, as [`check_cancelled`] answers.
    ///
    /// Not an `async fn`, which would hold a second copy of its arguments.
    #[allow(clippy::manual_async_fn)]
    fn fetch(
        &mut self,
        revision: Hash,
        floor: u64,
    ) -> impl Future<Output = Result<(), Cancelled>> + Send + '_ {
        async move {
            if !self.paging {
                return Ok(());
            }
            let mut listed_nothing = None;
            if let Ahead::On(ahead) = &mut self.ahead {
                match ahead
                    .wait_for(&self.repository, revision, &mut self.lowest_listed)
                    .await
                {
                    Waited::Held => {
                        ahead.request::<C>(&self.repository, floor);
                        return Ok(());
                    }
                    Waited::ListedNothing(number) => listed_nothing = Some(number),
                    Waited::NotHeld => {}
                }
            }
            let page = match Box::pin(remote_page::<C>(
                self.repository.clone(),
                revision,
                Some(floor),
                None,
            ))
            .await
            {
                Ok(Some(page)) => page,
                read => {
                    self.paging = false;
                    self.finish().await;
                    return match read {
                        Err(FindError::Cancelled(_)) => check_cancelled(),
                        _ => Ok(()),
                    };
                }
            };
            self.own_pages += 1;
            self.lowest_listed = self.lowest_listed.min(page.oldest);
            match &mut self.ahead {
                Ahead::On(ahead)
                    if ahead.held || listed_nothing.is_some_and(|number| page.newest < number) =>
                {
                    ahead.pass(page.oldest, &mut self.lowest_listed).await;
                    if ahead.pages.is_empty() {
                        ahead.next = page.oldest.saturating_sub(1);
                    }
                    ahead.held = false;
                    ahead.request::<C>(&self.repository, floor);
                }
                Ahead::On(_) => self.finish().await,
                Ahead::NotYet
                    if self.own_pages >= OWN_PAGES_BEFORE_AHEAD
                        && page.oldest.saturating_sub(1) > floor =>
                {
                    self.start_ahead(page, floor).await;
                }
                Ahead::NotYet | Ahead::Off => {}
            }
            Ok(())
        }
    }

    /// Requests the pages below `page`, the walk's last page of its own, where the pager takes a
    /// permit and reads the branch of the page's oldest revision from its metadata. The metadata
    /// is read once a walk, a cold path, so its future is boxed.
    ///
    /// Not an `async fn`, which would hold a second copy of its arguments.
    #[allow(clippy::manual_async_fn)]
    fn start_ahead(&mut self, page: Listed, floor: u64) -> impl Future<Output = ()> + Send + '_ {
        async move {
            let Ok(permit) = self.lines_ahead.clone().try_acquire_owned() else {
                return;
            };
            let read = Box::pin(Metadata::deserialize(
                self.repository.clone(),
                page.metadata,
            ))
            .await;
            let Some(branch) = read.ok().and_then(|metadata| metadata.get_branch().ok()) else {
                self.ahead = Ahead::Off;
                return;
            };
            let next = page.oldest.saturating_sub(1);
            lore_debug!(
                "Requesting pages of branch {branch} ahead of the walk from revision number {next}"
            );
            let mut ahead = PagesAhead {
                line: Arc::new(LineAhead::new(branch, permit)),
                next,
                pages: VecDeque::with_capacity(PAGES_AHEAD),
                held: false,
                retiring: Vec::new(),
            };
            ahead.request::<C>(&self.repository, floor);
            self.ahead = Ahead::On(ahead);
        }
    }

    /// Stops the pages requested ahead and waits for their tasks to end, as [`PagesAhead::end`]
    /// does, and returns the pager's permit: the pager requests no pages ahead again.
    #[lore_macro::test_pub]
    pub(crate) async fn finish(&mut self) {
        if let Ahead::On(ahead) = &mut self.ahead {
            ahead.end().await;
        }
        self.ahead = Ahead::Off;
    }
}

impl PagesAhead {
    /// Requests pages until [`PAGES_AHEAD`] are requested and not retired, or the next would list
    /// only revisions numbered `floor` or lower. Each page caches what `C` caches beside its
    /// states.
    fn request<C: PageCache>(&mut self, repository: &Arc<RepositoryContext>, floor: u64) {
        while self.pages.len() < PAGES_AHEAD && self.next > floor {
            let bottom = page_floor(self.next);
            let page = page_by_number::<C>(
                repository.clone(),
                self.line.clone(),
                self.next,
                bottom,
                floor,
            );
            self.pages
                .push_back((self.next, PageAhead::Requested(self.line.spawn(page))));
            self.next = bottom.saturating_sub(1);
        }
    }

    /// Retires the pages whose revision numbers down to the next page are all `below` or higher,
    /// the store holding the line down to the revision numbered `below`. A retired page that has
    /// ended and listed any of the line sets [`Self::held`], and lowers `lowest_listed` to the
    /// lowest revision number it listed. A retired page still in flight counts as listing none: the
    /// walk goes on without waiting for it, and [`Self::end`] waits for its task, which ends as
    /// [`LineAhead`] describes. The tasks of pages an earlier pass retired in flight that have
    /// ended are let go.
    async fn pass(&mut self, below: u64, lowest_listed: &mut u64) {
        self.retiring.retain(|task| !task.is_finished());
        loop {
            let Some((number, page)) = self.pages.front_mut() else {
                return;
            };
            let bottom = page_floor(*number);
            if bottom < below {
                return;
            }
            self.line.retire_down_to(bottom);
            if let Some(task) = page.take_in_flight() {
                self.retiring.push(task);
            }
            if let Some(listed) = page.listed().await {
                self.held = true;
                *lowest_listed = (*lowest_listed).min(listed);
            }
            self.pages.pop_front();
        }
    }

    /// Waits for the pages not waited for before, in the order requested, until the local store
    /// holds the state of `revision`, or a page lists none of the line, which stops the wait
    /// and is removed. A page waited for before listed the line, and had ended when the walk found
    /// the store lacked `revision`. The pages that list the line stay requested until
    /// [`Self::pass`] retires them or [`Self::end`] ends them, and lower `lowest_listed` to the
    /// lowest revision number they listed.
    ///
    /// Not an `async fn`, which would hold a second copy of its arguments.
    #[allow(clippy::manual_async_fn)]
    fn wait_for<'a>(
        &'a mut self,
        repository: &'a Arc<RepositoryContext>,
        revision: Hash,
        lowest_listed: &'a mut u64,
    ) -> impl Future<Output = Waited> + Send + 'a {
        async move {
            loop {
                {
                    let Some((index, (number, page))) = self
                        .pages
                        .iter_mut()
                        .enumerate()
                        .find(|(_, (_, page))| matches!(page, PageAhead::Requested(_)))
                    else {
                        return Waited::NotHeld;
                    };
                    let Some(listed) = page.listed().await else {
                        let number = *number;
                        self.pages.remove(index);
                        return Waited::ListedNothing(number);
                    };
                    *lowest_listed = (*lowest_listed).min(listed);
                }
                if stored_local(repository, revision).await {
                    self.held = true;
                    return Waited::Held;
                }
            }
        }
    }

    /// Stops the line, and waits for the tasks of the pages requested to end, those retired while
    /// in flight included, each as [`LineAhead`] describes.
    async fn end(&mut self) {
        self.line.stop();
        loop {
            if let Some(task) = self.retiring.pop() {
                task.await.ok();
                continue;
            }
            let Some((_, page)) = self.pages.front_mut() else {
                return;
            };
            page.listed().await;
            self.pages.pop_front();
        }
    }
}

/// Whether the local store of `repository` holds the state of `revision`.
fn stored_local(
    repository: &Arc<RepositoryContext>,
    revision: Hash,
) -> impl Future<Output = bool> + Send + use<> {
    immutable::is_stored_local(repository.clone(), Address::zero_context_hash(revision))
}

/// Reads the history line of the branch `ahead` names from revision number `number` from the remote
/// into the local store, down to revision number `bottom` or to the line's first revision numbered
/// `floor` or lower, as [`LinePager::fetch`] reads a page by hash signature. The remote's page
/// holds the revision its request names somewhere among the revisions it lists, newest first, and
/// the remote picks the page's size. So the line starts at the first revision the page lists as
/// numbered `number` or lower. Where a page ends above `bottom`, the page below it is read by the
/// page's cursor, or where it has none, from the revision number below its oldest revision, and the
/// line continues at the first parent of the line's last revision. The states of the line are
/// cached, and what `C` caches beside them, and the line ends at the first state that isn't its
/// revision's own, isn't numbered below the one above it, or isn't the first parent of the one
/// above it, and at a page whose cursor isn't the first parent of the line's last revision. Answers
/// the lowest revision number the pages listed of the line, none where they listed none.
///
/// Once `ahead` retires the page, the page ends as not fetched, answering none, at the next of
/// these it reaches: a request for a page, a request that failed, the cache of what `C` caches of a
/// page, or the write of a state. Once `ahead` is stopped, a request also fails at a wait that
/// gives way to a cancel of the call, as the transport's wait before it sends the request again. A
/// page caches what `C` caches before its states, as [`cache_listed`] describes.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn page_by_number<C: PageCache>(
    repository: Arc<RepositoryContext>,
    ahead: Arc<LineAhead>,
    number: u64,
    bottom: u64,
    floor: u64,
) -> impl Future<Output = Option<u64>> + Send {
    async move {
        let Ok(remote) = repository.remote().await else {
            return None;
        };
        let Ok(revision_protocol) = remote.revision(repository.id).await else {
            return None;
        };
        let mut start: RevisionListStart = RevisionListIdentifier {
            branch: ahead.branch,
            number,
        }
        .into();
        let mut above = number.saturating_add(1);
        let mut next = None;
        let mut listed_any = false;
        loop {
            if ahead.retired(bottom) {
                return None;
            }
            let response = match revision_protocol.revision_list(start).await {
                Ok(response) => response,
                Err(_) if ahead.retired(bottom) => return None,
                Err(err) => {
                    if listed_any {
                        lore_debug!(
                            "The remote lists no page of branch {} below revision number {above}: {err}",
                            ahead.branch
                        );
                    } else {
                        lore_debug!(
                            "The remote lists no page of branch {} from revision number {number}: {err}",
                            ahead.branch
                        );
                    }
                    return listed_any.then_some(above);
                }
            };
            let line = match next {
                Some(next) => response.items_from(next),
                None => response
                    .items
                    .iter()
                    .position(|item| item.number < above)
                    .map_or(&[][..], |first| &response.items[first..]),
            };
            let mut listed = 0;
            let mut gathered = C::listing(line.len());
            for item in line {
                let Some((item_number, parent, metadata)) =
                    line_state(item, next.unwrap_or(item.signature))
                        .ok()
                        .map(|state| {
                            (
                                state.revision_number,
                                state.parent[0],
                                state.metadata_hash(),
                            )
                        })
                        .filter(|&(item_number, ..)| item_number < above)
                else {
                    break;
                };
                C::list(&mut gathered, metadata);
                listed += 1;
                above = item_number;
                next = Some(parent);
                if item_number <= floor {
                    break;
                }
            }
            if listed == 0 {
                return listed_any.then_some(above);
            }
            if ahead.retired(bottom) {
                return None;
            }
            cache_listed(repository.clone(), C::addresses(gathered)).await;
            for item in &line[..listed] {
                if ahead.retired(bottom) {
                    return None;
                }
                let _ = cache_page_state(&repository, item).await;
            }
            listed_any = true;
            if above <= bottom.max(floor)
                || listed < line.len()
                || !response.next_revision.is_zero() && next != Some(response.next_revision)
            {
                return Some(above);
            }
            // `above` is above `bottom`, so the request's revision number is never 0, which the
            // remote reads as naming the branch's latest revision.
            start = if response.next_revision.is_zero() {
                RevisionListIdentifier {
                    branch: ahead.branch,
                    number: above - 1,
                }
                .into()
            } else {
                response.next_revision.into()
            };
        }
    }
}

/// The revision numbers of the newest and the oldest revision of a line a page lists, and the
/// metadata hash of the oldest, as their states record them.
#[derive(Clone, Copy)]
struct Listed {
    newest: u64,
    oldest: u64,
    metadata: Hash,
}

/// Reads the remote's page of the line from `revision`, which the local store lacks, ending at its
/// first revision numbered `floor` or lower where there is a floor. Answers what it listed of the
/// line, as [`Listed`] records it, none where it listed none or the remote cannot list it, and
/// appends each revision it listed to `history`, if any, with its number as its state records it,
/// read by [`verified_state`]. The line runs from `revision` through the first parent each state
/// names. A cancel of the call while the remote lists the page fails the read.
///
/// Without a floor the page's states and what `C` caches of the revisions on the line are cached,
/// as [`batch_load_history`] describes. The read fails where the page doesn't hold `revision`,
/// lists a revision of the line without its own state, or lists one that isn't the first parent of
/// the revision above it, and where the page's cursor, if set, isn't the first parent of its last
/// revision. With a floor, the states of the listed revisions are cached, and what `C` caches of
/// them, as [`LinePager::fetch`] describes, and the line ends at the first revision that isn't
/// the first parent of the one above it. A revision without its own state fails the read either
/// way.
async fn remote_page<C: PageCache>(
    repository: Arc<RepositoryContext>,
    revision: Hash,
    floor: Option<u64>,
    mut history: Option<&mut Vec<(u64, Hash)>>,
) -> Result<Option<Listed>, FindError> {
    let Ok(remote) = repository.remote().await else {
        return Ok(None);
    };
    let Ok(revision_protocol) = remote.revision(repository.id).await else {
        return Ok(None);
    };

    if let Some(floor) = floor {
        lore_debug!("Query remote for revision state history down to revision number {floor}");
    } else {
        lore_debug!("Query remote for revision state history");
    }

    let Some(response) = absent_unless::<_, _, FindError>(
        revision_protocol.revision_list(revision.into()).await,
        ProtocolError::is_cancelled,
        "listing the remote revisions",
    )?
    else {
        return Ok(None);
    };

    lore_debug!("Got {} revisions", response.items.len(),);

    let line = response.items_from(revision);
    if line.is_empty() && floor.is_none() {
        return Err(FindError::internal(format!(
            "the remote listed a page without revision {revision}, which it was asked for"
        )));
    }
    let mut listed = 0;
    let mut gathered = C::listing(line.len());
    let mut page: Option<Listed> = None;
    let mut next = revision;
    for item in line {
        let state = match line_state(item, next) {
            Ok(state) => state,
            Err(LineFault::OffTheLine { .. }) if floor.is_some() => break,
            Err(fault) => return Err(FindError::internal(fault.to_string())),
        };
        next = state.parent[0];
        let number = state.revision_number;
        C::list(&mut gathered, state.metadata_hash());
        if let Some(history) = history.as_deref_mut() {
            history.push((number, item.signature));
        }
        listed += 1;
        page = Some(Listed {
            newest: page.map_or(number, |page| page.newest),
            oldest: number,
            metadata: state.metadata_hash(),
        });
        if floor.is_some_and(|floor| number <= floor) {
            break;
        }
    }
    if floor.is_some() {
        cache_listed(repository.clone(), C::addresses(gathered)).await;
        cache_page_states(repository, &line[..listed], 0).await;
        return Ok(page);
    }
    if !response.next_revision.is_zero()
        && let Err(fault) = LineFault::check(response.next_revision, next)
    {
        return Err(FindError::internal(fault.to_string()));
    }

    let unverified = response.items.len() - line.len();

    cache_listed(repository.clone(), C::addresses(gathered)).await;
    cache_page_states(repository, &response.items, unverified).await;

    Ok(page)
}

/// Cache the per-item state blobs from a remote `revision_list` response into
/// the local immutable store. Each item carries the 320-byte serialized
/// `StateData` for its revision; verifying its blake3 hash against the
/// `signature` lets the local cache absorb the response without a follow-up
/// fetch and protects against a server returning bytes that do not match the
/// signature it advertises.
pub fn cache_revision_list_states(
    repository: Arc<RepositoryContext>,
    items: &[lore_transport::RevisionItem],
) -> impl Future<Output = ()> + '_ {
    cache_page_states(repository, items, items.len())
}

/// Boxed version of [`cache_revision_list_states`] for cross-crate use, in every build: a resolve
/// takes it only where it lists the revisions to find a revision number, a cold path.
pub fn cache_revision_list_states_boxed(
    repository: Arc<RepositoryContext>,
    items: &[lore_transport::RevisionItem],
) -> crate::BoxFuture<'_, ()> {
    Box::pin(cache_revision_list_states(repository, items))
}

/// Write the states a remote page's `items` carry to the local immutable store, so the revisions
/// they describe are read without a remote fetch. Each of the first `unverified` items is written
/// where its state is its revision's own, as [`holds_its_state`] checks, so bytes that don't hash
/// to the item's signature are not stored. Each item after them is one the caller has checked the
/// same way, as [`line_state`] does, so it is written without hashing it again. Each is written
/// as [`cache_page_state`] writes it.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
pub(crate) fn cache_page_states(
    repository: Arc<RepositoryContext>,
    items: &[lore_transport::RevisionItem],
    mut unverified: usize,
) -> impl Future<Output = ()> + '_ {
    async move {
        for item in items {
            if unverified > 0 {
                unverified -= 1;
                if !holds_its_state(item) {
                    continue;
                }
            }
            let _ = cache_page_state(&repository, item).await;
        }
    }
}

/// Writes the state `item` carries to the local immutable store as a revision state, cached with
/// local priority and not written to the remote. A caller that ignores a failed write leaves the
/// state to be read from the remote when it is next needed.
fn cache_page_state(
    repository: &Arc<RepositoryContext>,
    item: &lore_transport::RevisionItem,
) -> impl Future<Output = Result<Address, ImmutableError>> + use<> {
    immutable::write(
        repository.clone(),
        Context::default(),
        item.state.clone(),
        immutable::write_options_from_repository(repository.clone())
            .with_revision_state()
            .with_local_cache_priority()
            .no_remote_write(),
    )
}

/// Whether `item` carries its revision's state: the bytes its signature is the hash of.
fn holds_its_state(item: &lore_transport::RevisionItem) -> bool {
    item.state.len() == std::mem::size_of::<StateData>()
        && Hash::hash_buffer(&item.state) == item.signature
}

/// The state `item` carries, where that state is the revision's own, as [`holds_its_state`]
/// checks, and its header carries the state magic. The number and metadata beside it in the item
/// are the server's claim; the state's are the ones its signature fixes.
pub fn verified_state(item: &lore_transport::RevisionItem) -> Option<StateData> {
    if !holds_its_state(item) {
        return None;
    }
    StateData::read_from_bytes(&item.state)
        .ok()
        .filter(StateData::has_state_magic)
}

/// The state `item` carries, as [`verified_state`] reads it, where `item` is `held`, the revision
/// a line through first parents holds at the item's place. Otherwise answers how the item breaks
/// the line, its state checked first.
pub(crate) fn line_state(
    item: &lore_transport::RevisionItem,
    held: Hash,
) -> Result<StateData, LineFault> {
    let state = verified_state(item).ok_or(LineFault::WithoutItsState(item.signature))?;
    LineFault::check(item.signature, held)?;
    Ok(state)
}

/// How an item of a remote page, or the page's cursor, breaks a line through first parents.
pub(crate) enum LineFault {
    /// The item, named by its hash signature, doesn't carry its own state.
    WithoutItsState(Hash),
    /// The page names revision `named` where the line holds revision `held`.
    OffTheLine { named: Hash, held: Hash },
}

impl LineFault {
    /// Fails where `named`, the revision a page names at a place of the line, isn't `held`, the
    /// revision the line holds there.
    pub(crate) fn check(named: Hash, held: Hash) -> Result<(), Self> {
        if named == held {
            Ok(())
        } else {
            Err(Self::OffTheLine { named, held })
        }
    }
}

impl std::fmt::Display for LineFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WithoutItsState(revision) => write!(
                f,
                "the remote listed revision {revision} without its own state"
            ),
            Self::OffTheLine { named, held } => write!(
                f,
                "the remote named revision {named} where the line holds revision {held}"
            ),
        }
    }
}

/// Data for the event reporting a revision found by a search.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreRevisionFindEventData {
    /// Signature of the revision that was found.
    pub signature: Hash,
}

pub enum FindOptions {
    KeyValue { key: LoreString, value: LoreString },
    Number(u64),
}

pub(crate) async fn find(
    repository: Arc<RepositoryContext>,
    options: FindOptions,
) -> Result<(), FindError> {
    let (_current_revision, current_branch) = crate::instance::load_current_anchor(&repository)
        .await
        .forward_any::<FindError>("deserializing current anchor")?;

    let result = match options {
        FindOptions::KeyValue { key, value } => {
            let value = if !value.is_empty() {
                Some(value.as_str())
            } else {
                None
            };
            revision_by_metadata(
                repository.clone(),
                current_branch,
                Hash::default(),
                key.as_str(),
                value,
            )
            .await
        }
        FindOptions::Number(number) => {
            if number == 0 {
                Err(FindError::internal("no revision specified"))
            } else {
                revision_by_number(repository.clone(), current_branch, Hash::default(), number)
                    .await
            }
        }
    };

    match result {
        Ok(signature) => {
            event::LoreEvent::RevisionFind(LoreRevisionFindEventData { signature }).send();
            Ok(())
        }
        Err(err) => {
            event::LoreEvent::RevisionFind(LoreRevisionFindEventData {
                signature: Hash::default(),
            })
            .send();
            Err(err)
        }
    }
}

/// Boxed version of [`find`] for cross-crate use.
pub fn find_boxed(
    repository: Arc<RepositoryContext>,
    options: FindOptions,
) -> crate::BoxFuture<'static, Result<(), FindError>> {
    Box::pin(find(repository, options))
}
