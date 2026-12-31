// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A remote revision service that answers revision lists with fixed pages, and a store that
//! counts the reads reaching it.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use bytes::Bytes;
use futures::future::BoxFuture;
use lore_base::error::Disconnected;
use lore_base::error::NotFound;
use lore_base::types::Address;
use lore_base::types::BranchId;
use lore_base::types::BranchPoint;
use lore_base::types::Context;
use lore_base::types::Fragment;
use lore_base::types::Hash;
use lore_base::types::Partition;
use lore_revision::metadata::Metadata;
use lore_revision::repository::RemoteState;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::prefetch::StopWhen;
use lore_revision::state::allow_all_repositories;
use lore_storage::FlushOptions;
use lore_storage::ImmutableStore;
use lore_storage::KeyType;
use lore_storage::MutableStore;
use lore_storage::StoreError;
use lore_storage::StoreGetData;
use lore_storage::StoreMatch;
use lore_storage::StoreMatchResult;
use lore_storage::StoreObliterateStats;
use lore_storage::immutable_store::CopyBehavior;
use lore_storage::test_util::Answered;
use lore_storage::test_util::HookedStore;
use lore_storage::test_util::StoreCall;
use lore_transport::BranchListResponse;
use lore_transport::BranchPushError;
use lore_transport::BranchPushResponse;
use lore_transport::BranchQueryResponse;
use lore_transport::BranchRecord;
use lore_transport::Connection;
use lore_transport::MetadataSetResult;
use lore_transport::ProtocolError;
use lore_transport::Revision;
use lore_transport::RevisionItem;
use lore_transport::RevisionListResponse;
use lore_transport::RevisionListStart;
use tokio::sync::Notify;
use zerocopy::IntoBytes;

use crate::helper::in_memory;

/// What a page answers: a revision number on the remote's branch, or a revision signature.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Anchor {
    Number(u64),
    Signature(Hash),
}

struct Page {
    anchor: Anchor,
    items: Vec<(u64, Hash)>,
    older: Hash,
}

/// A remote holding one branch at `latest`, with its metadata at `metadata`, which answers a query
/// by any name with that branch, and one by the ID of another branch, where it is built
/// [`Self::lacking_others`], with not found. It answers a revision list with the page registered
/// for its anchor and counts the revision lists it is asked for. An anchor with no page is not
/// found, a list for an anchor registered as failing fails, a list for an anchor registered as
/// cancelling cancels its call and fails as cancelled, and a list for an anchor registered as
/// stalling is answered only once [`Self::release_stalls`] is called, or once a list for an anchor
/// registered with [`Self::releasing_stalls_at`] is asked for. A page item carries the state of a
/// revision the remote holds, and no state otherwise. A remote with a `refusal` answers every
/// branch query with it, one with a `first_refusal` answers its first branch query with it, one
/// with a `cancelled_query` cancels the call at that branch query and fails it as cancelled, and
/// one built `deleted` answers that its branch is deleted. It records each name a branch query asks
/// for, and each anchor a revision list asks for. It answers a branch create with its branch, at
/// `latest` with its metadata at `metadata`, in the scope it holds as `assigned`, and records the
/// scope each create names. A remote [`Self::recording`] records each list asked of it.
pub(crate) struct PagedRemote {
    branch: BranchId,
    latest: Hash,
    metadata: Hash,
    deleted: bool,
    lacks_others: bool,
    pages: Vec<Page>,
    failures: Vec<(Anchor, ProtocolError)>,
    cancels: Vec<(Anchor, lore_revision::runtime::Cancellation)>,
    stalls: Vec<Anchor>,
    /// The anchors whose lists release the stalled lists.
    stall_releases: Vec<Anchor>,
    /// Closed once the stalled lists are released.
    released: tokio::sync::Semaphore,
    /// Signalled when a list left unanswered starts.
    stalled: Notify,
    /// Signalled when a list left unanswered is dropped before it is released.
    abandoned: Notify,
    /// Signalled when a list left unanswered ends, released or dropped.
    stall_ended: Notify,
    /// How many lists left unanswered have not ended.
    unanswered: AtomicUsize,
    /// How many lists left unanswered were dropped before they were released.
    abandoned_lists: AtomicUsize,
    held: Vec<RemoteRevision>,
    /// The metadata hash a page item carries for a revision, by signature; zero for any other.
    listed_metadata: Vec<(Hash, Hash)>,
    lists: AtomicUsize,
    refusal: Option<ProtocolError>,
    /// The branch query, counted from one, that cancels the call and fails as cancelled, with the
    /// call.
    cancelled_query: Option<(usize, lore_revision::runtime::Cancellation)>,
    queries: AtomicUsize,
    first_refusal: std::sync::Mutex<Option<ProtocolError>>,
    queried_names: std::sync::Mutex<Vec<String>>,
    listed_anchors: std::sync::Mutex<Vec<Anchor>>,
    created_scopes: std::sync::Mutex<Vec<Option<lore_revision::scope::ScopeId>>>,
    assigned: Option<lore_revision::scope::ScopeId>,
    requests: Option<Arc<Requests>>,
}

/// A list left unanswered by a [`PagedRemote`]. When dropped, counts the list as ended, and where
/// it was not released, as abandoned.
struct Stall<'a> {
    remote: &'a PagedRemote,
    released: bool,
}

impl Drop for Stall<'_> {
    fn drop(&mut self) {
        if !self.released {
            self.remote.abandoned_lists.fetch_add(1, Ordering::SeqCst);
        }
        self.remote.unanswered.fetch_sub(1, Ordering::SeqCst);
        if !self.released {
            self.remote.abandoned.notify_one();
        }
        self.remote.stall_ended.notify_waiters();
    }
}

/// How long a remote recording its requests in [`Requests`] takes to answer each.
pub(crate) const REQUEST_DELAY: std::time::Duration = std::time::Duration::from_millis(2);

/// A request to a remote: a revision list from an anchor, or a get of an address from its storage.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Request {
    List(Anchor),
    Get(Address),
}

/// The requests made to the remotes sharing it, in the order they started, each with its depth: one
/// more than the deepest request that ended before it started, so that the deepest request counts
/// the round trips waited for one after another.
#[derive(Default)]
pub(crate) struct Requests {
    log: Mutex<Vec<Logged>>,
}

struct Logged {
    request: Request,
    in_flight: bool,
    depth: usize,
}

/// A request a [`Requests`] records as in flight until dropped.
pub(crate) struct InFlight<'a> {
    requests: &'a Requests,
    index: usize,
}

impl Requests {
    /// Records `request` as started, and in flight until the answer is dropped.
    pub(crate) fn start(&self, request: Request) -> InFlight<'_> {
        let mut log = self.log.lock().expect("the request log's lock");
        let depth = 1 + log
            .iter()
            .filter(|logged| !logged.in_flight)
            .map(|logged| logged.depth)
            .max()
            .unwrap_or(0);
        log.push(Logged {
            request,
            in_flight: true,
            depth,
        });
        InFlight {
            requests: self,
            index: log.len() - 1,
        }
    }

    /// Whether `request` was recorded and has ended.
    pub(crate) fn ended(&self, request: Request) -> bool {
        self.log
            .lock()
            .expect("the request log's lock")
            .iter()
            .any(|logged| logged.request == request && !logged.in_flight)
    }

    /// The requests recorded, in the order they started, each with its depth.
    pub(crate) fn recorded(&self) -> Vec<(Request, usize)> {
        self.log
            .lock()
            .expect("the request log's lock")
            .iter()
            .map(|logged| (logged.request, logged.depth))
            .collect()
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.requests.log.lock().expect("the request log's lock")[self.index].in_flight = false;
    }
}

/// A revision, with the state a page item carries for it.
#[derive(Clone)]
pub(crate) struct RemoteRevision {
    pub signature: Hash,
    pub state: Bytes,
}

/// The revision numbered `number`, with `parent` as its self parent and `metadata` as its metadata
/// hash, written nowhere the walk reads. A revision written with the same three is this one.
pub(crate) async fn remote_revision(number: u64, parent: Hash, metadata: Hash) -> RemoteRevision {
    remote_revision_in(
        &crate::branch::null_repository().await,
        number,
        parent,
        metadata,
    )
    .await
}

/// [`remote_revision`], serialized in `scratch`, a [`crate::branch::null_repository`] that any
/// number of revisions can share.
pub(crate) async fn remote_revision_in(
    scratch: &Arc<RepositoryContext>,
    number: u64,
    parent: Hash,
    metadata: Hash,
) -> RemoteRevision {
    remote_merge_in(scratch, number, [parent, Hash::default()], metadata).await
}

/// [`remote_revision_in`] with `parents` as its self parent and its other parent.
pub(crate) async fn remote_merge_in(
    scratch: &Arc<RepositoryContext>,
    number: u64,
    [parent, other]: [Hash; 2],
    metadata: Hash,
) -> RemoteRevision {
    let token = scratch
        .try_write_token()
        .expect("a null context carries a write token");
    let state = lore_revision::state::State::new();
    state.set_parent_self(parent);
    state.set_parent_other(other);
    state.set_revision_number(number);
    state.set_metadata_hash(metadata);
    let signature = state
        .serialize(scratch.clone(), token)
        .await
        .expect("serializing the revision state");
    let state = Bytes::copy_from_slice(state.state_data().as_bytes());
    assert_eq!(
        Hash::hash_buffer(&state),
        signature,
        "a revision's signature is the hash of its state"
    );
    RemoteRevision { signature, state }
}

/// The hash of metadata naming `branch` as the branch of a revision, written to the local store of
/// `stores`.
pub(crate) async fn branch_metadata(stores: &ClientStores, branch: BranchId) -> Hash {
    let mut metadata = Metadata::new();
    metadata
        .set_branch(branch)
        .expect("the metadata holds the branch");
    metadata
        .serialize_local(stores.writer.clone())
        .await
        .expect("writing the metadata")
}

/// Revisions numbered 1 to `count` that only the remote holds, oldest first, each with `metadata`
/// as its metadata hash.
pub(crate) async fn remote_line(count: u64, metadata: Hash) -> Vec<RemoteRevision> {
    let scratch = crate::branch::null_repository().await;
    let mut line: Vec<RemoteRevision> = Vec::new();
    for number in 1..=count {
        let parent = line.last().map_or(Hash::default(), |below| below.signature);
        line.push(remote_revision_in(&scratch, number, parent, metadata).await);
    }
    line
}

/// The metadata key that marks one revision of a [`served_line`].
pub(crate) const MARK: &str = "mark";

/// A line of `count` revisions numbered from 1, oldest first, each with metadata of its own naming
/// `branch`, that of the revision numbered `marked` also holding [`MARK`]. The metadata of each
/// line is unlike any other line's, so no read of another test's metadata holds it. The states and
/// the metadata are written to the local store of `source` alone, for a
/// [`crate::immutable::serving::ServingStorage`] to serve. Answers the line and the metadata hash
/// of each of its revisions.
pub(crate) async fn served_line(
    source: &ClientStores,
    branch: BranchId,
    count: u64,
    marked: u64,
) -> (Vec<RemoteRevision>, Vec<Hash>) {
    let line_id = next_line();
    let mut line: Vec<RemoteRevision> = Vec::with_capacity(count as usize);
    let mut metadata = Vec::with_capacity(count as usize);
    for number in 1..=count {
        let mut written = numbered_metadata(branch, line_id, number);
        if number == marked {
            written
                .set_string(MARK, "marked")
                .expect("the metadata holds the mark");
        }
        let hash = written
            .serialize_local(source.writer.clone())
            .await
            .expect("writing the metadata");
        let parent = line.last().map_or(Hash::default(), |below| below.signature);
        line.push(remote_revision_in(&source.writer, number, parent, hash).await);
        metadata.push(hash);
    }
    (line, metadata)
}

/// A number no other line of a test of this binary takes, for [`numbered_metadata`].
pub(crate) fn next_line() -> u64 {
    static LINES: AtomicUsize = AtomicUsize::new(0);
    LINES.fetch_add(1, Ordering::Relaxed) as u64
}

/// Metadata naming `branch`, the line `line` from [`next_line`], and `number`, so that it is unlike
/// the metadata of any other revision of the line or of another line.
pub(crate) fn numbered_metadata(branch: BranchId, line: u64, number: u64) -> Metadata {
    let mut metadata = Metadata::new();
    metadata
        .set_u64("line", line)
        .expect("the metadata holds the line");
    metadata
        .set_branch(branch)
        .expect("the metadata holds the branch");
    metadata
        .set_u64("number", number)
        .expect("the metadata holds the number");
    metadata
}

/// A remote holding `line` of [`served_line`] at its newest revision, listing each revision with
/// its metadata hash of `metadata`, and the pages `pages` name, each by its anchor and the revision
/// numbers of its newest and its oldest revision.
pub(crate) fn served_remote(
    branch: BranchId,
    line: &[RemoteRevision],
    metadata: &[Hash],
    pages: &[(Anchor, u64, u64)],
) -> PagedRemote {
    let mut remote = PagedRemote::new(branch, line[line.len() - 1].signature).holding(line);
    for (revision, metadata) in line.iter().zip(metadata) {
        remote = remote.listing_metadata(revision.signature, *metadata);
    }
    for &(anchor, newest, oldest) in pages {
        remote = remote.page(anchor, span(line, newest, oldest), Hash::default());
    }
    remote
}

/// A [`served_line`] of a branch, with the metadata hash of each revision and storage serving the
/// line's states and metadata, each get after a delay, as a remote some way off answers.
pub(crate) struct ServedLine {
    pub branch: BranchId,
    pub line: Vec<RemoteRevision>,
    pub metadata: Vec<Hash>,
    pub storage: Arc<crate::immutable::serving::ServingStorage>,
}

impl ServedLine {
    /// A [`served_line`] of `count` revisions of `branch`, the one numbered `marked` marked.
    pub(crate) async fn new(branch: BranchId, count: u64, marked: u64) -> Self {
        Self::serving(branch, count, marked, |_| {
            crate::immutable::serving::Serving::delaying(std::time::Duration::from_millis(2))
        })
        .await
    }

    /// [`Self::new`], its storage serving as `serving` says, given the metadata hash of each
    /// revision of the line.
    pub(crate) async fn serving(
        branch: BranchId,
        count: u64,
        marked: u64,
        serving: impl FnOnce(&[Hash]) -> crate::immutable::serving::Serving,
    ) -> Self {
        let source = client_stores().await;
        let (line, metadata) = served_line(&source, branch, count, marked).await;
        let storage = crate::immutable::serving::serving_remote(&source.writer, serving(&metadata));
        Self {
            branch,
            line,
            metadata,
            storage,
        }
    }

    /// A remote holding the line, as [`served_remote`] builds it with `pages`.
    pub(crate) fn remote(&self, pages: &[(Anchor, u64, u64)]) -> PagedRemote {
        served_remote(self.branch, &self.line, &self.metadata, pages)
    }

    /// A client on the empty stores `stores`, with `remote` as its remote and the line's storage.
    pub(crate) fn client(
        &self,
        stores: &ClientStores,
        remote: Arc<PagedRemote>,
    ) -> Arc<RepositoryContext> {
        client_on_storage(stores, remote, vec![self.storage.clone()])
    }

    /// [`Self::client`], telling a failed local read apart from a miss
    /// ([`RepositoryContext::strict_local_reads`]).
    pub(crate) fn strict_client(
        &self,
        stores: &ClientStores,
        remote: Arc<PagedRemote>,
    ) -> Arc<RepositoryContext> {
        Arc::new(
            client_context(
                stores,
                Some(remote),
                vec![self.storage.clone()],
                (Arc::default(), None),
            )
            .strict_local_reads(),
        )
    }

    /// How many states of the line the storage was asked for.
    pub(crate) fn states_asked(&self) -> usize {
        let asked = self.storage.asked();
        self.line
            .iter()
            .filter(|revision| asked.contains(&Address::zero_context_hash(revision.signature)))
            .count()
    }

    /// How many metadata blobs of the line the storage was asked for.
    pub(crate) fn metadata_asked(&self) -> usize {
        let asked = self.storage.asked();
        self.metadata
            .iter()
            .filter(|hash| asked.contains(&Address::zero_context_hash(**hash)))
            .count()
    }

    /// Whether the local store of `client` holds every state and every metadata blob of the line.
    pub(crate) async fn stored_in(&self, client: &Arc<RepositoryContext>) -> (bool, bool) {
        let states: Vec<Hash> = self
            .line
            .iter()
            .map(|revision| revision.signature)
            .collect();
        (
            !stored_locally(client, &states).await.contains(&false),
            !stored_locally(client, &self.metadata)
                .await
                .contains(&false),
        )
    }
}

/// The pages a walk down `line` of a thousand revisions from its newest reads: two pages by hash
/// signature, and those below by revision number from the numbers a pager requests them from. Where
/// `alone`, the walk reads its newest revision alone, so its second page is that of the next
/// revision.
pub(crate) fn thousand_pages(line: &[RemoteRevision], alone: bool) -> Vec<(Anchor, u64, u64)> {
    let mut pages = if alone {
        vec![
            (signature_of(line, 1000), 1000, 901),
            (signature_of(line, 999), 999, 900),
            (Anchor::Number(899), 899, 801),
        ]
    } else {
        vec![
            (signature_of(line, 1000), 1000, 901),
            (signature_of(line, 900), 900, 801),
        ]
    };
    for top in (100..=800).rev().step_by(100) {
        pages.push((Anchor::Number(top), top, top - 99));
    }
    pages
}

/// The page items of `line` from the revision numbered `newest` down to the one numbered `oldest`.
pub(crate) fn span(line: &[RemoteRevision], newest: u64, oldest: u64) -> Vec<(u64, Hash)> {
    (oldest..=newest)
        .rev()
        .map(|number| (number, line[number as usize - 1].signature))
        .collect()
}

/// The hash signature anchor of the revision numbered `number` of `line`.
pub(crate) fn signature_of(line: &[RemoteRevision], number: u64) -> Anchor {
    Anchor::Signature(line[number as usize - 1].signature)
}

/// A remote holding `line`, whose latest is the line's newest revision, that lists the pages of a
/// hundred revisions a walk down the line reads: the first two by hash signature, and those below
/// them by revision number on `branch`.
pub(crate) fn paging_remote(branch: BranchId, line: &[RemoteRevision]) -> PagedRemote {
    let newest = line.len() as u64;
    let mut remote = PagedRemote::new(branch, line[line.len() - 1].signature).holding(line);
    for top in (1..=newest).rev().step_by(100) {
        let oldest = top.saturating_sub(99).max(1);
        let anchor = if top + 200 > newest {
            signature_of(line, top)
        } else {
            Anchor::Number(top)
        };
        remote = remote.page(anchor, span(line, top, oldest), Hash::default());
    }
    remote
}

/// The anchors `remote` was asked to list by hash signature, in order, and by number, newest
/// first.
pub(crate) fn anchors(remote: &PagedRemote) -> (Vec<Anchor>, Vec<u64>) {
    let listed = remote.listed_anchors();
    let signatures = listed
        .iter()
        .filter(|anchor| matches!(anchor, Anchor::Signature(_)))
        .copied()
        .collect();
    let mut numbers: Vec<u64> = listed
        .iter()
        .filter_map(|anchor| match anchor {
            Anchor::Number(number) => Some(*number),
            Anchor::Signature(_) => None,
        })
        .collect();
    numbers.sort_unstable_by(|a, b| b.cmp(a));
    (signatures, numbers)
}

/// `revision` in each way a page can list it without its own state: with no state, with its state
/// cut short, and with `other`'s state. Each comes with its name, and with what a remote holding
/// it carries for it, if anything.
pub(crate) fn without_its_own_state(
    revision: &RemoteRevision,
    other: &RemoteRevision,
) -> [(&'static str, Option<RemoteRevision>); 3] {
    [
        ("missing", None),
        (
            "cut short",
            Some(RemoteRevision {
                signature: revision.signature,
                state: revision.state.slice(..revision.state.len() / 2),
            }),
        ),
        (
            "another revision's",
            Some(RemoteRevision {
                signature: revision.signature,
                state: other.state.clone(),
            }),
        ),
    ]
}

/// A page that a test names, as its name, its items and its cursor.
pub(crate) type NamedPage = (&'static str, Vec<(u64, Hash)>, Hash);

/// The pages for `asked` that do not continue its line, each with its name and its cursor: one
/// listing `stray` where the line holds `parent`, the first parent of `asked`, one whose cursor
/// names `stray`, and one without `asked`. `stray` is numbered as `parent` is, so only the parent
/// link tells it from the line.
pub(crate) fn off_the_line(asked: (u64, Hash), parent: Hash, stray: Hash) -> [NamedPage; 3] {
    let below = asked.0 - 1;
    [
        (
            "a revision off the line",
            vec![asked, (below, stray)],
            Hash::default(),
        ),
        ("a cursor off the line", vec![asked], stray),
        (
            "a page without the revision asked for",
            vec![(below, parent)],
            Hash::default(),
        ),
    ]
}

/// A local revision numbered 4 above two revisions only the remote holds, numbered 3 and 2, which
/// the remote lists in one page asked for at 3, one of them without its own state.
pub(crate) struct AboveUnverified {
    /// Which of the two the page lists without its own state: the revision asked for, or the one
    /// below it.
    pub position: &'static str,
    /// How the page lists it, as [`without_its_own_state`] names it.
    pub kind: &'static str,
    pub local: Hash,
    pub client: Arc<RepositoryContext>,
    /// A context over the client's stores that can write to them.
    pub writer: Arc<RepositoryContext>,
}

/// [`AboveUnverified`] for each position and each way [`without_its_own_state`] names, its local
/// revision with `metadata` as its metadata hash. Another revision's state numbers the revision in
/// order on the line, so only a check of the state finds it.
pub(crate) async fn above_unverified(metadata: Hash) -> Vec<AboveUnverified> {
    let deeper = remote_revision(2, Hash::default(), Hash::from([0xA0; 32])).await;
    let below = remote_revision(3, deeper.signature, Hash::from([0xA0; 32])).await;
    let other_at_3 = remote_revision(3, Hash::default(), Hash::from([0xB0; 32])).await;
    let other_at_1 = remote_revision(1, Hash::default(), Hash::from([0xB0; 32])).await;
    let mut cases = Vec::new();
    for (position, unverified, verified, other) in [
        ("the revision asked for", &below, &deeper, &other_at_3),
        ("a revision below it", &deeper, &below, &other_at_1),
    ] {
        for (kind, listed) in without_its_own_state(unverified, other) {
            let stores = client_stores().await;
            let state = lore_revision::state::State::new();
            state.set_parent_self(below.signature);
            state.set_revision_number(4);
            state.set_metadata_hash(metadata);
            let token = stores
                .writer
                .try_write_token()
                .expect("a null context carries a write token");
            let local = state
                .serialize(stores.writer.clone(), token)
                .await
                .expect("serializing the local revision");
            let remote = PagedRemote::new(BranchId::from([7; 16]), local)
                .holding(listed.iter().chain([verified]))
                .page(
                    Anchor::Signature(below.signature),
                    vec![(3, below.signature), (2, deeper.signature)],
                    Hash::default(),
                );
            cases.push(AboveUnverified {
                position,
                kind,
                local,
                client: client_on(&stores, Arc::new(remote)),
                writer: stores.writer,
            });
        }
    }
    cases
}

impl PagedRemote {
    pub(crate) fn new(branch: BranchId, latest: Hash) -> Self {
        Self {
            branch,
            latest,
            metadata: Hash::default(),
            deleted: false,
            lacks_others: false,
            pages: Vec::new(),
            failures: Vec::new(),
            cancels: Vec::new(),
            stalls: Vec::new(),
            stall_releases: Vec::new(),
            released: tokio::sync::Semaphore::new(0),
            stalled: Notify::new(),
            abandoned: Notify::new(),
            stall_ended: Notify::new(),
            unanswered: AtomicUsize::new(0),
            abandoned_lists: AtomicUsize::new(0),
            held: Vec::new(),
            listed_metadata: Vec::new(),
            lists: AtomicUsize::new(0),
            refusal: None,
            cancelled_query: None,
            queries: AtomicUsize::new(0),
            first_refusal: std::sync::Mutex::default(),
            queried_names: std::sync::Mutex::default(),
            listed_anchors: std::sync::Mutex::default(),
            created_scopes: std::sync::Mutex::default(),
            assigned: None,
            requests: None,
        }
    }

    /// Record each revision list in `requests`, and answer it after [`REQUEST_DELAY`], as a remote
    /// some way off answers.
    pub(crate) fn recording(mut self, requests: Arc<Requests>) -> Self {
        self.requests = Some(requests);
        self
    }

    /// Hold the branch's metadata at `metadata`.
    pub(crate) fn metadata(mut self, metadata: Hash) -> Self {
        self.metadata = metadata;
        self
    }

    /// Answer a branch create in `scope`, whichever scope the create names.
    pub(crate) fn assigning(mut self, scope: Option<lore_revision::scope::ScopeId>) -> Self {
        self.assigned = scope;
        self
    }

    /// Answer that the branch is deleted, as an archived branch is.
    pub(crate) fn deleted(mut self) -> Self {
        self.deleted = true;
        self
    }

    /// Answer a query by the ID of another branch that the remote doesn't hold it.
    pub(crate) fn lacking_others(mut self) -> Self {
        self.lacks_others = true;
        self
    }

    /// Answer every branch query with `refusal`.
    pub(crate) fn refusing(mut self, refusal: ProtocolError) -> Self {
        self.refusal = Some(refusal);
        self
    }

    /// Cancel `call` at the `nth` branch query, counted from one, and fail that query as cancelled,
    /// as a query that a cancel of its call ends. Every other query is answered.
    pub(crate) fn cancelling_query(
        mut self,
        nth: usize,
        call: lore_revision::runtime::Cancellation,
    ) -> Self {
        self.cancelled_query = Some((nth, call));
        self
    }

    /// Answer the first branch query with `refusal`.
    pub(crate) fn refusing_first(mut self, refusal: ProtocolError) -> Self {
        self.first_refusal = std::sync::Mutex::new(Some(refusal));
        self
    }

    /// The branch the remote holds.
    pub(crate) fn branch(&self) -> BranchId {
        self.branch
    }

    /// Answer `anchor` with `items`, newest first, and `older` as the cursor to the page
    /// below.
    pub(crate) fn page(mut self, anchor: Anchor, items: Vec<(u64, Hash)>, older: Hash) -> Self {
        self.pages.push(Page {
            anchor,
            items,
            older,
        });
        self
    }

    /// Hold `revisions`, so a page item for one carries its state.
    pub(crate) fn holding<'a>(
        mut self,
        revisions: impl IntoIterator<Item = &'a RemoteRevision>,
    ) -> Self {
        self.held.extend(revisions.into_iter().cloned());
        self
    }

    /// List `revision` with `metadata` as its metadata hash.
    pub(crate) fn listing_metadata(mut self, revision: Hash, metadata: Hash) -> Self {
        self.listed_metadata.push((revision, metadata));
        self
    }

    /// Fail every list for `anchor` with `failure`.
    pub(crate) fn failing(mut self, anchor: Anchor, failure: ProtocolError) -> Self {
        self.failures.push((anchor, failure));
        self
    }

    /// Cancel `call` at every list for `anchor`, and fail the list as cancelled, as a list that a
    /// cancel of its call ends.
    pub(crate) fn cancelling(
        mut self,
        anchor: Anchor,
        call: lore_revision::runtime::Cancellation,
    ) -> Self {
        self.cancels.push((anchor, call));
        self
    }

    /// Leave every list for `anchor` unanswered until the stalled lists are released.
    pub(crate) fn stalling(mut self, anchor: Anchor) -> Self {
        self.stalls.push(anchor);
        self
    }

    /// Release the stalled lists when a list for `anchor` is asked for.
    pub(crate) fn releasing_stalls_at(mut self, anchor: Anchor) -> Self {
        self.stall_releases.push(anchor);
        self
    }

    /// Answer every list left unanswered, and leave none unanswered from now on.
    pub(crate) fn release_stalls(&self) {
        self.released.close();
    }

    /// How many lists left unanswered were dropped before they were released.
    pub(crate) fn lists_abandoned(&self) -> usize {
        self.abandoned_lists.load(Ordering::SeqCst)
    }

    pub(crate) fn lists(&self) -> usize {
        self.lists.load(Ordering::Relaxed)
    }

    /// The scopes the branch creates named, in order.
    pub(crate) fn created_scopes(&self) -> Vec<Option<lore_revision::scope::ScopeId>> {
        self.created_scopes
            .lock()
            .expect("the created scopes' lock")
            .clone()
    }

    /// The names the branch queries asked for, in order.
    pub(crate) fn queried_names(&self) -> Vec<String> {
        self.queried_names
            .lock()
            .expect("the queried names' lock")
            .clone()
    }

    /// The anchors the revision lists asked for, in order.
    pub(crate) fn listed_anchors(&self) -> Vec<Anchor> {
        self.listed_anchors
            .lock()
            .expect("the listed anchors' lock")
            .clone()
    }

    /// Wait until a list left unanswered starts.
    pub(crate) async fn stalled(&self) {
        self.stalled.notified().await;
    }

    /// Wait until a list left unanswered is dropped before it is released.
    pub(crate) async fn abandoned(&self) {
        self.abandoned.notified().await;
    }

    /// Wait until `count` lists are left unanswered at once.
    pub(crate) async fn unanswered(&self, count: usize) {
        while self.unanswered.load(Ordering::SeqCst) < count {
            self.stalled.notified().await;
        }
    }

    /// How many lists are left unanswered now.
    pub(crate) fn lists_unanswered(&self) -> usize {
        self.unanswered.load(Ordering::SeqCst)
    }

    /// Wait until every list left unanswered has ended, released or dropped.
    pub(crate) async fn all_stalls_ended(&self) {
        loop {
            let ended = self.stall_ended.notified();
            if self.unanswered.load(Ordering::SeqCst) == 0 {
                return;
            }
            ended.await;
        }
    }
}

/// Whether the local immutable store of `repository` holds the state of each of `revisions`.
pub(crate) async fn stored_locally(
    repository: &Arc<RepositoryContext>,
    revisions: &[Hash],
) -> Vec<bool> {
    let mut stored = Vec::with_capacity(revisions.len());
    for &revision in revisions {
        let address = Address::zero_context_hash(revision);
        stored.push(lore_revision::immutable::is_stored_local(repository.clone(), address).await);
    }
    stored
}

/// Stores in the local store of `client`, under the content `hash`, a payload that does not
/// decode, as a damaged local copy of it reads.
pub(crate) async fn store_damaged(client: &Arc<RepositoryContext>, hash: Hash) {
    let payload = Bytes::from_static(b"damaged");
    let fragment = Fragment {
        flags: lore_base::types::FragmentFlags::PayloadCompressedZstd.bits(),
        size_payload: payload.len() as u32,
        size_content: 320,
    };
    lore_storage::test_util::accepting_unvalidated_puts(client.immutable_store().put(
        client.id,
        Address::zero_context_hash(hash),
        fragment,
        Some(payload),
        false,
    ))
    .await
    .expect("the damaged payload is stored");
}

/// The in-memory stores of a client.
pub(crate) struct ClientStores {
    pub immutable: Arc<dyn ImmutableStore>,
    pub mutable: Arc<dyn MutableStore>,
    /// A context over the stores that can write the revisions the client holds locally.
    pub writer: Arc<RepositoryContext>,
}

pub(crate) async fn client_stores() -> ClientStores {
    let (immutable, mutable) = lore_revision::repository::create_client_memory_stores()
        .await
        .expect("in-memory stores should be creatable");
    stores_over(immutable, mutable)
}

/// [`client_stores`] whose immutable store counts the reads reaching it.
pub(crate) async fn counted_client_stores() -> (ClientStores, Arc<CountingStore>) {
    let (immutable, mutable) = lore_revision::repository::create_client_memory_stores()
        .await
        .expect("in-memory stores should be creatable");
    counted_stores_over(immutable, mutable)
}

/// Client stores over `immutable` and `mutable`, the immutable store counting the reads reaching
/// `immutable`.
pub(crate) fn counted_stores_over(
    immutable: Arc<dyn ImmutableStore>,
    mutable: Arc<dyn MutableStore>,
) -> (ClientStores, Arc<CountingStore>) {
    let counting = Arc::new(CountingStore {
        inner: immutable,
        payloads: AtomicUsize::new(0),
        queries: AtomicUsize::new(0),
        failing: AtomicBool::new(false),
        failing_hashes: Mutex::new(Vec::new()),
        lost_hashes: Mutex::new(Vec::new()),
        counted_hashes: Mutex::new(Vec::new()),
        failing_query: Mutex::new(None),
        failing_metadata: Mutex::new(Vec::new()),
        durable_only: AtomicBool::new(false),
        held_reads: HashGate::new(),
        held: AtomicUsize::new(0),
        most_held: AtomicUsize::new(0),
        held_puts: HashGate::new(),
        put_held: Notify::new(),
        puts_cut: AtomicUsize::new(0),
    });
    (stores_over(counting.clone(), mutable), counting)
}

/// [`client_stores`] whose mutable store runs `hook` before each load, store, compare-and-swap and
/// list it forwards.
pub(crate) async fn hooked_client_stores(
    hook: impl Fn(StoreCall, Hash, KeyType) -> Result<(), StoreError> + Send + Sync + 'static,
) -> ClientStores {
    answering_client_stores(hook, None).await
}

/// [`hooked_client_stores`] whose mutable store also shows each load, store and compare-and-swap
/// it answers without an error to `answered`, if any ([`HookedStore`]), so a test can write
/// between a command's calls.
pub(crate) async fn answering_client_stores(
    hook: impl Fn(StoreCall, Hash, KeyType) -> Result<(), StoreError> + Send + Sync + 'static,
    answered: Option<Answered>,
) -> ClientStores {
    let (immutable, mutable) = lore_revision::repository::create_client_memory_stores()
        .await
        .expect("in-memory stores should be creatable");
    stores_over(immutable, HookedStore::wrap(mutable, hook, answered))
}

impl ClientStores {
    /// A context over the stores, as `writer` is, whose local reads take a failed read as a miss,
    /// as a client's do.
    pub(crate) fn probing_reader(&self) -> Arc<RepositoryContext> {
        let mut context = RepositoryContext::new_null_context(
            self.immutable.clone(),
            self.mutable.clone(),
            allow_all_repositories(),
        );
        context.local_reads = lore_revision::repository::LocalReads::Probe;
        Arc::new(context)
    }

    /// A context over the stores, as `writer` is, whose local reads tell a failed read apart from
    /// a miss ([`RepositoryContext::strict_local_reads`]).
    pub(crate) fn strict_reader(&self) -> Arc<RepositoryContext> {
        Arc::new(
            RepositoryContext::new_null_context(
                self.immutable.clone(),
                self.mutable.clone(),
                allow_all_repositories(),
            )
            .strict_local_reads(),
        )
    }
}

fn stores_over(immutable: Arc<dyn ImmutableStore>, mutable: Arc<dyn MutableStore>) -> ClientStores {
    let writer = Arc::new(RepositoryContext::new_null_context(
        immutable.clone(),
        mutable.clone(),
        allow_all_repositories(),
    ));
    ClientStores {
        immutable,
        mutable,
        writer,
    }
}

/// The reads that reached a [`CountingStore`]'s store since they were last taken: the payloads
/// read, and the addresses queried.
#[derive(Debug, PartialEq)]
pub(crate) struct Reads {
    pub payloads: usize,
    pub queries: usize,
}

/// An immutable store that counts the reads reaching the store it wraps, and fails each payload
/// read after [`Self::fail_reads`] is called, and each of the hashes [`Self::fail_reads_of`]
/// names, and answers each read of the hashes [`Self::lose_reads_of`] names as content it doesn't
/// hold. After [`Self::report_durable_only`] it answers each query as a server's store does. The
/// query [`Self::fail_query_of`] names fails once its gate opens, and the metadata read
/// [`Self::fail_metadata_read_of`] names fails. It holds each payload read of the hashes
/// [`Self::hold_reads_of`] names until released, and each put of the hashes
/// [`Self::hold_puts_of`] names until [`Self::release_puts`]. It counts the payload reads of each
/// hash [`Self::count_reads_of`] names.
pub(crate) struct CountingStore {
    inner: Arc<dyn ImmutableStore>,
    payloads: AtomicUsize,
    queries: AtomicUsize,
    failing: AtomicBool,
    failing_hashes: Mutex<Vec<Hash>>,
    lost_hashes: Mutex<Vec<Hash>>,
    /// The hashes whose payload reads are counted one by one, each with its count.
    counted_hashes: Mutex<Vec<(Hash, usize)>>,
    failing_query: Mutex<Option<(Address, BoxFuture<'static, ()>)>>,
    failing_metadata: Mutex<Vec<Address>>,
    durable_only: AtomicBool,
    held_reads: HashGate,
    /// Payload reads held now.
    held: AtomicUsize,
    /// The most payload reads held at once.
    most_held: AtomicUsize,
    held_puts: HashGate,
    /// Notified as each held put starts to wait.
    put_held: Notify,
    /// Held puts dropped before they were released.
    puts_cut: AtomicUsize,
}

/// The hashes whose calls a [`CountingStore`] holds, each until it is released.
struct HashGate {
    /// The hashes held. A held call waits until its hash leaves the list.
    hashes: tokio::sync::watch::Sender<Vec<Hash>>,
}

impl HashGate {
    fn new() -> Self {
        Self {
            hashes: tokio::sync::watch::Sender::new(Vec::new()),
        }
    }

    /// Hold each call naming one of `hashes` from now on.
    fn hold(&self, hashes: impl IntoIterator<Item = Hash>) {
        self.hashes.send_modify(|held| held.extend(hashes));
    }

    /// Whether a call naming `hash` is held.
    fn holds(&self, hash: &Hash) -> bool {
        self.hashes.borrow().contains(hash)
    }

    /// Let the held calls naming `hash` go on, and hold none of them from now on.
    fn release_of(&self, hash: &Hash) {
        self.hashes
            .send_modify(|held| held.retain(|other| other != hash));
    }

    /// Let every held call go on, and hold none from now on.
    fn release(&self) {
        self.hashes.send_modify(Vec::clear);
    }

    /// Waits until the calls naming `hash` are released.
    async fn released(&self, hash: &Hash) {
        // The gate keeps the sender, so the wait ends only at a release.
        let mut hashes = self.hashes.subscribe();
        hashes.wait_for(|held| !held.contains(hash)).await.ok();
    }
}

/// A put a [`CountingStore`] holds. Dropped before it is released, it counts the put as cut.
struct HeldPut<'a> {
    cut: &'a AtomicUsize,
    released: bool,
}

impl Drop for HeldPut<'_> {
    fn drop(&mut self) {
        if !self.released {
            self.cut.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl CountingStore {
    /// The reads counted since the last call.
    pub(crate) fn take_reads(&self) -> Reads {
        Reads {
            payloads: self.payloads.swap(0, Ordering::Relaxed),
            queries: self.queries.swap(0, Ordering::Relaxed),
        }
    }

    /// Answer each payload read from now on with `Disconnected`, which no local read retries, a
    /// read held at the call included once it is released.
    pub(crate) fn fail_reads(&self) {
        self.failing.store(true, Ordering::Relaxed);
    }

    /// Answer each payload read of one of `hashes` from now on with `Disconnected`, a read held at
    /// the call included once it is released.
    pub(crate) fn fail_reads_of(&self, hashes: impl IntoIterator<Item = Hash>) {
        self.failing_hashes
            .lock()
            .expect("the failing hashes are never poisoned")
            .extend(hashes);
    }

    /// Answer each payload read of one of `hashes` from now on as content the store doesn't hold,
    /// as for an obliterated or a pruned revision.
    pub(crate) fn lose_reads_of(&self, hashes: impl IntoIterator<Item = Hash>) {
        self.lost_hashes
            .lock()
            .expect("the lost hashes are never poisoned")
            .extend(hashes);
    }

    /// Count each payload read of `hash` from now on, for [`Self::reads_of`].
    pub(crate) fn count_reads_of(&self, hash: Hash) {
        self.counted_hashes
            .lock()
            .expect("the counted hashes are never poisoned")
            .push((hash, 0));
    }

    /// The payload reads of `hash` since [`Self::count_reads_of`] named it.
    pub(crate) fn reads_of(&self, hash: Hash) -> usize {
        self.counted_hashes
            .lock()
            .expect("the counted hashes are never poisoned")
            .iter()
            .find(|(counted, _)| *counted == hash)
            .map_or(0, |(_, reads)| *reads)
    }

    /// Hold each payload read of one of `hashes` from now on, until [`Self::release_reads_of`]
    /// names its hash or [`Self::release_reads`].
    pub(crate) fn hold_reads_of(&self, hashes: impl IntoIterator<Item = Hash>) {
        self.held_reads.hold(hashes);
    }

    /// The most payload reads held at once so far.
    pub(crate) fn most_held(&self) -> usize {
        self.most_held.load(Ordering::Relaxed)
    }

    /// Let the held payload reads of `hash` go on, and hold none of them from now on.
    pub(crate) fn release_reads_of(&self, hash: Hash) {
        self.held_reads.release_of(&hash);
    }

    /// Let every held payload read go on, and hold none from now on.
    pub(crate) fn release_reads(&self) {
        self.held_reads.release();
    }

    /// A walk's stop that answers true each time it is asked once the store has held `reads`
    /// payload reads at once, and the flag it sets the first time it does.
    pub(crate) fn stop_once_held(self: &Arc<Self>, reads: usize) -> (StopWhen, Arc<AtomicBool>) {
        let told = Arc::new(AtomicBool::new(false));
        let store = self.clone();
        let stop: StopWhen = {
            let told = told.clone();
            Arc::new(move || {
                let stop = store.most_held() >= reads;
                told.fetch_or(stop, Ordering::SeqCst);
                stop
            })
        };
        (stop, told)
    }

    /// Waits for the release of `hash` where it is one whose reads are held.
    async fn hold(&self, hash: &Hash) {
        if !self.held_reads.holds(hash) {
            return;
        }
        let now = self.held.fetch_add(1, Ordering::Relaxed) + 1;
        self.most_held.fetch_max(now, Ordering::Relaxed);
        self.held_reads.released(hash).await;
        self.held.fetch_sub(1, Ordering::Relaxed);
    }

    /// Hold each put of one of `hashes` from now on, until [`Self::release_puts`].
    pub(crate) fn hold_puts_of(&self, hashes: impl IntoIterator<Item = Hash>) {
        self.held_puts.hold(hashes);
    }

    /// Waits until a held put waits for [`Self::release_puts`].
    pub(crate) async fn put_held(&self) {
        self.put_held.notified().await;
    }

    /// Let every held put go on, and hold none from now on.
    pub(crate) fn release_puts(&self) {
        self.held_puts.release();
    }

    /// How many held puts were dropped before they were released, each a write cut short.
    pub(crate) fn puts_cut(&self) -> usize {
        self.puts_cut.load(Ordering::SeqCst)
    }

    /// Waits for [`Self::release_puts`] where `hash` is one whose puts are held.
    async fn hold_put(&self, hash: &Hash) {
        if !self.held_puts.holds(hash) {
            return;
        }
        let mut put = HeldPut {
            cut: &self.puts_cut,
            released: false,
        };
        self.put_held.notify_one();
        self.held_puts.released(hash).await;
        put.released = true;
    }

    /// Answer the next query naming `address` with `Disconnected` once `gate` completes.
    pub(crate) fn fail_query_of(&self, address: Address, gate: BoxFuture<'static, ()>) {
        *self
            .failing_query
            .lock()
            .expect("the failing query is never poisoned") = Some((address, gate));
    }

    /// Answer the next metadata read of `address` with `Disconnected`.
    pub(crate) fn fail_metadata_read_of(&self, address: Address) {
        self.failing_metadata
            .lock()
            .expect("the failing metadata reads are never poisoned")
            .push(address);
    }

    /// The gate of the failing query, taken where `addresses` names its address.
    fn failing_query_gate(&self, addresses: &[Address]) -> Option<BoxFuture<'static, ()>> {
        let mut failing = self
            .failing_query
            .lock()
            .expect("the failing query is never poisoned");
        if failing
            .as_ref()
            .is_some_and(|(address, _)| addresses.contains(address))
        {
            return failing.take().map(|(_, gate)| gate);
        }
        None
    }

    /// Answer each query from now on with what it holds as durable and none of it as held
    /// locally, as a server's store reports what it holds.
    pub(crate) fn report_durable_only(&self) {
        self.durable_only.store(true, Ordering::Relaxed);
    }

    fn fails(&self, hash: &Hash) -> bool {
        self.failing.load(Ordering::Relaxed)
            || self
                .failing_hashes
                .lock()
                .expect("the failing hashes are never poisoned")
                .contains(hash)
    }
}

#[async_trait]
impl ImmutableStore for CountingStore {
    fn is_local(&self) -> bool {
        self.inner.is_local()
    }

    async fn hold_for_command(
        self: Arc<Self>,
    ) -> Result<Option<lore_storage::local::store_lock::StoreGuard>, StoreError> {
        self.inner.clone().hold_for_command().await
    }

    fn isolates_partitions(&self) -> bool {
        self.inner.isolates_partitions()
    }

    fn read_scope(&self) -> StoreMatch {
        self.inner.read_scope()
    }

    fn query_scope(&self) -> StoreMatch {
        self.inner.query_scope()
    }

    async fn get(
        self: Arc<Self>,
        partition: Partition,
        address: Address,
    ) -> Result<StoreGetData, StoreError> {
        if self.fails(&address.hash) {
            return Err(StoreError::from(Disconnected));
        }
        if self
            .lost_hashes
            .lock()
            .expect("the lost hashes are never poisoned")
            .contains(&address.hash)
        {
            return Err(StoreError::from(lore_storage::AddressNotFound::from(
                address,
            )));
        }
        self.payloads.fetch_add(1, Ordering::Relaxed);
        if let Some((_, reads)) = self
            .counted_hashes
            .lock()
            .expect("the counted hashes are never poisoned")
            .iter_mut()
            .find(|(counted, _)| *counted == address.hash)
        {
            *reads += 1;
        }
        self.hold(&address.hash).await;
        if self.fails(&address.hash) {
            return Err(StoreError::from(Disconnected));
        }
        self.inner.clone().get(partition, address).await
    }

    async fn get_metadata(
        self: Arc<Self>,
        partition: Partition,
        address: Address,
    ) -> Result<StoreGetData, StoreError> {
        let failing = {
            let mut failing = self
                .failing_metadata
                .lock()
                .expect("the failing metadata reads are never poisoned");
            let found = failing.iter().position(|failing| *failing == address);
            found.map(|index| failing.swap_remove(index)).is_some()
        };
        if failing {
            return Err(StoreError::from(Disconnected));
        }
        self.inner.clone().get_metadata(partition, address).await
    }

    async fn query(
        self: Arc<Self>,
        partition: Partition,
        addresses: &[Address],
        results: &mut [StoreMatchResult],
    ) -> Result<(), StoreError> {
        self.queries.fetch_add(addresses.len(), Ordering::Relaxed);
        if let Some(gate) = self.failing_query_gate(addresses) {
            gate.await;
            return Err(StoreError::from(Disconnected));
        }
        self.inner
            .clone()
            .query(partition, addresses, results)
            .await?;
        if self.durable_only.load(Ordering::Relaxed) {
            for result in results.iter_mut() {
                result.stored_durable |= result.stored_local;
                result.stored_local = false;
            }
        }
        Ok(())
    }

    async fn put(
        self: Arc<Self>,
        partition: Partition,
        address: Address,
        fragment: Fragment,
        payload: Option<Bytes>,
        force: bool,
    ) -> Result<(), StoreError> {
        self.hold_put(&address.hash).await;
        self.inner
            .clone()
            .put(partition, address, fragment, payload, force)
            .await
    }

    async fn obliterate(
        self: Arc<Self>,
        partition: Partition,
        address: Address,
        stats: Arc<StoreObliterateStats>,
    ) -> Result<(), StoreError> {
        self.inner
            .clone()
            .obliterate(partition, address, stats)
            .await
    }

    async fn evict(
        self: Arc<Self>,
        max_capacity: usize,
        sync_data: bool,
        sink: Option<lore_storage::gc_event::GcEventSinkRef>,
    ) -> Result<usize, StoreError> {
        self.inner
            .clone()
            .evict(max_capacity, sync_data, sink)
            .await
    }

    async fn compact(
        self: Arc<Self>,
        max_size: usize,
        at: Option<usize>,
        sync_data: bool,
        sink: Option<lore_storage::gc_event::GcEventSinkRef>,
    ) -> Result<Option<usize>, StoreError> {
        self.inner
            .clone()
            .compact(max_size, at, sync_data, sink)
            .await
    }

    async fn compact_resume_at(self: Arc<Self>) -> Option<usize> {
        self.inner.clone().compact_resume_at().await
    }

    fn max_query_batch(&self) -> Option<usize> {
        self.inner.max_query_batch()
    }

    async fn flush(self: Arc<Self>, options: FlushOptions) -> Result<(), StoreError> {
        self.inner.clone().flush(options).await
    }

    async fn verify(self: Arc<Self>, heal: bool) -> Result<(), StoreError> {
        self.inner.clone().verify(heal).await
    }

    async fn copy(
        self: Arc<Self>,
        source_partition: Partition,
        source_address: Address,
        destination_partition: Partition,
        destination_context: Context,
        behavior: CopyBehavior,
    ) -> Result<(), StoreError> {
        self.inner
            .clone()
            .copy(
                source_partition,
                source_address,
                destination_partition,
                destination_context,
                behavior,
            )
            .await
    }
}

/// A client context on `stores` whose remote is `remote`, with storage that fails every request as
/// disconnected, which a read of it does not retry.
pub(crate) fn client_on(stores: &ClientStores, remote: Arc<PagedRemote>) -> Arc<RepositoryContext> {
    client_on_storage(stores, remote, vec![Arc::new(UnreachableStorage)])
}

/// [`client_on`], whose remote answers its revision requests with `revision`.
pub(crate) fn client_on_revision(
    stores: &ClientStores,
    revision: Arc<dyn Revision>,
) -> Arc<RepositoryContext> {
    Arc::new(client_context(
        stores,
        Some(revision),
        vec![Arc::new(UnreachableStorage)],
        (Arc::default(), None),
    ))
}

/// Remote storage that answers every request with `Disconnected`.
struct UnreachableStorage;

#[async_trait]
impl lore_transport::Storage for UnreachableStorage {
    async fn session_start(&self, _: Partition, _: &str) -> Result<u32, ProtocolError> {
        Err(ProtocolError::from(Disconnected))
    }

    async fn session_stop(&self, _: u32) -> Result<(), ProtocolError> {
        Ok(())
    }

    async fn get(&self, _: u32, _: &Address) -> Result<(Fragment, Bytes), ProtocolError> {
        Err(ProtocolError::from(Disconnected))
    }

    async fn put(
        &self,
        _: u32,
        _: Address,
        _: Fragment,
        _: Option<Bytes>,
    ) -> Result<(), ProtocolError> {
        Err(ProtocolError::from(Disconnected))
    }

    async fn query(&self, _: u32, _: &[Address]) -> Result<Bytes, ProtocolError> {
        Err(ProtocolError::from(Disconnected))
    }

    async fn verify(
        &self,
        _: u32,
        _: &Address,
        _: bool,
    ) -> Result<lore_base::types::VerifyResult, ProtocolError> {
        Err(ProtocolError::from(Disconnected))
    }

    async fn copy(
        &self,
        _: u32,
        _: Partition,
        _: Address,
        _: Context,
    ) -> Result<(), ProtocolError> {
        Err(ProtocolError::from(Disconnected))
    }
}

/// A client context on `stores` whose remote is `remote`, with `storage` as the remote's storage.
pub(crate) fn client_on_storage(
    stores: &ClientStores,
    remote: Arc<PagedRemote>,
    storage: Vec<Arc<dyn lore_transport::Storage>>,
) -> Arc<RepositoryContext> {
    viewing_client_on_storage(stores, remote, storage, Arc::default())
}

/// A client context on `stores` with no remote, as an offline instance holds, under the view and
/// ignore rules of `filter`.
pub(crate) fn viewing_offline_client(
    stores: &ClientStores,
    filter: Arc<lore_revision::filter::Filter>,
) -> Arc<RepositoryContext> {
    Arc::new(client_context(stores, None, Vec::new(), (filter, None)))
}

/// [`client_on_storage`] under the view and ignore rules of `filter`.
pub(crate) fn viewing_client_on_storage(
    stores: &ClientStores,
    remote: Arc<PagedRemote>,
    storage: Vec<Arc<dyn lore_transport::Storage>>,
    filter: Arc<lore_revision::filter::Filter>,
) -> Arc<RepositoryContext> {
    viewing_client_at(stores, remote, storage, (filter, None))
}

/// [`viewing_client_on_storage`] of an instance at `paths`, where given.
pub(crate) fn viewing_client_at(
    stores: &ClientStores,
    remote: Arc<PagedRemote>,
    storage: Vec<Arc<dyn lore_transport::Storage>>,
    (filter, paths): (
        Arc<lore_revision::filter::Filter>,
        Option<lore_revision::repository::RepositoryPaths>,
    ),
) -> Arc<RepositoryContext> {
    Arc::new(client_context(
        stores,
        Some(remote),
        storage,
        (filter, paths),
    ))
}

/// A client context on `stores` that holds a write token, with `remote` as its remote or none.
/// Built in the calling execution context, as a command builds its contexts, so a dry run's store
/// discards its writes.
pub(crate) fn writing_client_on(
    stores: &ClientStores,
    remote: Option<Arc<PagedRemote>>,
) -> Arc<RepositoryContext> {
    Arc::new(
        client_context(
            stores,
            remote.map(|remote| remote as Arc<dyn Revision>),
            Vec::new(),
            (Arc::default(), None),
        )
        .with_write_token(in_memory::token()),
    )
}

/// [`writing_client_on`] whose remote stores its fragments on `storage`, uploading what it writes.
pub(crate) fn uploading_client_on(
    stores: &ClientStores,
    remote: Arc<PagedRemote>,
    storage: Vec<Arc<dyn lore_transport::Storage>>,
) -> Arc<RepositoryContext> {
    let client = Arc::new(
        client_context(stores, Some(remote), storage, (Arc::default(), None))
            .with_write_token(in_memory::token()),
    );
    client.set_disable_upload(false);
    client
}

fn client_context(
    stores: &ClientStores,
    remote: Option<Arc<dyn Revision>>,
    storage: Vec<Arc<dyn lore_transport::Storage>>,
    (filter, paths): (
        Arc<lore_revision::filter::Filter>,
        Option<lore_revision::repository::RepositoryPaths>,
    ),
) -> RepositoryContext {
    let repository_id = lore_revision::lore::RepositoryId::default();
    let remote = match remote {
        Some(remote) => RemoteState::Connected(Connection::detached_revision(
            storage,
            Ok(()),
            repository_id,
            remote,
        )),
        None => RemoteState::Offline,
    };
    RepositoryContext::new_with_state(
        paths,
        stores.immutable.clone(),
        stores.mutable.clone(),
        repository_id,
        lore_revision::instance::InstanceId::default(),
        remote,
        filter,
        None,
    )
}

/// A client context on in-memory stores whose remote is `remote`, and a context over the same
/// stores that can write the revisions the client holds locally.
pub(crate) async fn client_and_writer(
    remote: Arc<PagedRemote>,
) -> (Arc<RepositoryContext>, Arc<RepositoryContext>) {
    let stores = client_stores().await;
    (client_on(&stores, remote), stores.writer)
}

/// A local revision on a branch created from revision 3 of a line only the remote holds.
pub(crate) struct BranchedFromRemoteLine {
    /// The remote's line, revision 1 first.
    pub remote_line: Vec<Hash>,
    pub local: Hash,
    pub client: Arc<RepositoryContext>,
    /// A context over the client's stores that can write to them.
    pub writer: Arc<RepositoryContext>,
    pub remote: Arc<PagedRemote>,
}

/// The page items for revisions `numbers` of `remote_line`, in the order given.
pub(crate) fn numbered(remote_line: &[Hash], numbers: &[u64]) -> Vec<(u64, Hash)> {
    numbers
        .iter()
        .map(|&number| (number, remote_line[number as usize - 1]))
        .collect()
}

/// [`BranchedFromRemoteLine`] over a remote line of six revisions, which the remote serves
/// from a cached segment holding all six when asked for revision 3.
pub(crate) async fn branched_from_cached_segment() -> BranchedFromRemoteLine {
    branched_from_remote_line(|remote, remote_line| {
        remote.page(
            Anchor::Signature(remote_line[2]),
            numbered(remote_line, &[6, 5, 4, 3, 2, 1]),
            Hash::default(),
        )
    })
    .await
}

/// [`BranchedFromRemoteLine`] over a remote line of six revisions, which the remote walks two
/// at a time from its latest revision. `parent_pages` adds what the remote answers when asked
/// for revision 3, the parent of the local revision.
pub(crate) async fn branched_from_remote_line(
    parent_pages: impl FnOnce(PagedRemote, &[Hash]) -> PagedRemote,
) -> BranchedFromRemoteLine {
    let mut revisions = Vec::new();
    let mut parent = Hash::default();
    for number in 1..=6 {
        let revision = remote_revision(number, parent, Hash::from([0xA0; 32])).await;
        parent = revision.signature;
        revisions.push(revision);
    }
    let remote_line: Vec<Hash> = revisions
        .iter()
        .map(|revision| revision.signature)
        .collect();
    let remote = PagedRemote::new(BranchId::from([7; 16]), remote_line[5])
        .holding(&revisions)
        .page(
            Anchor::Signature(remote_line[5]),
            numbered(&remote_line, &[6, 5]),
            remote_line[3],
        )
        .page(
            Anchor::Signature(remote_line[4]),
            numbered(&remote_line, &[5, 4, 3, 2, 1]),
            Hash::default(),
        )
        .page(
            Anchor::Signature(remote_line[3]),
            numbered(&remote_line, &[4, 3, 2, 1]),
            Hash::default(),
        );
    let remote = Arc::new(parent_pages(remote, &remote_line));
    let (client, writer) = client_and_writer(remote.clone()).await;

    let state = lore_revision::state::State::new();
    state.set_parent_self(remote_line[2]);
    state.set_revision_number(4);
    let token = writer
        .try_write_token()
        .expect("a null context carries a write token");
    let local = state
        .serialize(writer.clone(), token)
        .await
        .expect("serializing the local revision");

    BranchedFromRemoteLine {
        remote_line,
        local,
        client,
        writer,
        remote,
    }
}

#[async_trait]
impl Revision for PagedRemote {
    async fn branch_create(
        &self,
        _: BranchId,
        _: &str,
        _: &str,
        _: &str,
        _: &[BranchPoint],
        scope: Option<lore_revision::scope::ScopeId>,
    ) -> Result<BranchRecord, lore_transport::BranchCreateError> {
        self.created_scopes
            .lock()
            .expect("the created scopes' lock")
            .push(scope);
        Ok(BranchRecord {
            id: self.branch,
            latest: self.latest,
            metadata: self.metadata,
            scope: self.assigned,
            ..BranchRecord::default()
        })
    }

    async fn branch_delete(&self, _: BranchId) -> Result<(), ProtocolError> {
        unreachable!("no test of a paged remote deletes a branch")
    }

    async fn branch_query(
        &self,
        branch: Option<BranchId>,
        name: Option<&str>,
    ) -> Result<BranchQueryResponse, ProtocolError> {
        if let Some(name) = name {
            self.queried_names
                .lock()
                .expect("the queried names' lock")
                .push(name.to_string());
        }
        if let Some(refusal) = &self.refusal {
            return Err(refusal.clone());
        }
        let asked = self.queries.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some((nth, call)) = &self.cancelled_query
            && asked == *nth
        {
            call.cancel();
            return Err(ProtocolError::from(lore_base::error::Cancelled));
        }
        if self.lacks_others && branch.is_some_and(|branch| branch != self.branch) {
            return Err(ProtocolError::from(NotFound));
        }
        assert!(
            branch.is_none_or(|branch| branch == self.branch),
            "the remote's branch is queried by its id or by a name: got {branch:?}"
        );
        if let Some(refusal) = self
            .first_refusal
            .lock()
            .expect("the first refusal's lock")
            .take()
        {
            return Err(refusal);
        }
        Ok(BranchQueryResponse {
            id: self.branch,
            latest: self.latest,
            metadata: self.metadata,
            deleted: self.deleted,
            ..Default::default()
        })
    }

    async fn branch_push(
        &self,
        _: BranchId,
        _: Hash,
        _: bool,
        _: bool,
    ) -> Result<BranchPushResponse, BranchPushError> {
        unreachable!("no test of a paged remote pushes a branch")
    }

    async fn branch_list(
        &self,
        _: Option<&str>,
        _: bool,
    ) -> Result<BranchListResponse, ProtocolError> {
        unreachable!("no test of a paged remote lists branches")
    }

    async fn revision_list(
        &self,
        start: RevisionListStart,
    ) -> Result<RevisionListResponse, ProtocolError> {
        self.lists.fetch_add(1, Ordering::Relaxed);
        let anchor = match start {
            RevisionListStart::Identifier(identifier) => {
                assert_eq!(
                    identifier.branch, self.branch,
                    "the remote's branch is listed"
                );
                Anchor::Number(identifier.number)
            }
            RevisionListStart::Signature(signature) => Anchor::Signature(signature),
        };
        self.listed_anchors
            .lock()
            .expect("the listed anchors' lock")
            .push(anchor);
        let _in_flight = match &self.requests {
            Some(requests) => {
                let in_flight = requests.start(Request::List(anchor));
                tokio::time::sleep(REQUEST_DELAY).await;
                Some(in_flight)
            }
            None => None,
        };
        if let Some((_, call)) = self
            .cancels
            .iter()
            .find(|(cancelling, _)| *cancelling == anchor)
        {
            call.cancel();
            return Err(ProtocolError::from(lore_base::error::Cancelled));
        }
        if let Some((_, failure)) = self.failures.iter().find(|(failing, _)| *failing == anchor) {
            return Err(failure.clone());
        }
        if self.stall_releases.contains(&anchor) {
            self.release_stalls();
        }
        if self.stalls.contains(&anchor) && !self.released.is_closed() {
            self.unanswered.fetch_add(1, Ordering::SeqCst);
            let mut stall = Stall {
                remote: self,
                released: false,
            };
            self.stalled.notify_one();
            // The semaphore has no permit: the wait ends when it closes.
            self.released.acquire().await.ok();
            stall.released = true;
        }
        let Some(page) = self.pages.iter().find(|page| page.anchor == anchor) else {
            return Err(ProtocolError::from(NotFound));
        };
        Ok(RevisionListResponse {
            items: page
                .items
                .iter()
                .map(|&(number, signature)| RevisionItem {
                    number,
                    signature,
                    metadata: self
                        .listed_metadata
                        .iter()
                        .find(|(revision, _)| *revision == signature)
                        .map_or_default(|&(_, metadata)| metadata),
                    state: self
                        .held
                        .iter()
                        .find(|revision| revision.signature == signature)
                        .map_or_default(|revision| revision.state.clone()),
                })
                .collect(),
            next_revision: page.older,
            previous_revision: Hash::default(),
        })
    }

    async fn branch_metadata_get(&self, _: BranchId) -> Result<Hash, ProtocolError> {
        unreachable!("no test of a paged remote reads branch metadata")
    }

    async fn branch_metadata_set(
        &self,
        _: BranchId,
        _: Hash,
        _: Hash,
    ) -> Result<MetadataSetResult, ProtocolError> {
        unreachable!("no test of a paged remote writes branch metadata")
    }
}
