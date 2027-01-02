// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The `Acquire` stream of `lore.lock.v1.CausalLockService`, over the in-memory causal lock
//! store: its authorization at `Open`, the stream-level refusals, the outcome of each entry, the
//! tiebreak between overlapping transactions, the confirm and what the stream leaves when it
//! ends without one.

use std::num::NonZeroU32;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::Bytes;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::LockResource;
use lore_proto::lore::error::v1::ErrorReason;
use lore_proto::lore::lock::v1 as lock_v1;
use lore_proto::lore::lock::v1::Outcome;
use lore_proto::lore::lock::v1::acquire_request::Msg;
use lore_proto::lore::lock::v1::acquire_response::Msg as Answer;
use lore_revision::branch;
use lore_revision::branch::BranchLatestStatus;
use lore_revision::link::LinkFlags;
use lore_revision::lock::LockStore;
use lore_revision::lock::causal::CausalLockStore;
use lore_revision::lock::causal::Chain;
use lore_revision::lock::causal::Clock;
use lore_revision::lock::causal::FileKey;
use lore_revision::lock::causal::Kept;
use lore_revision::lock::causal::Latest;
use lore_revision::lock::causal::Lease;
use lore_revision::lock::causal::OffProtocol;
use lore_revision::lock::causal::Reservation;
use lore_revision::lock::causal::Seed;
use lore_revision::lock::causal::entry_key;
use lore_revision::lock::causal::metrics::CausalLockInstrumentProvider;
use lore_revision::lock::causal::metrics::CausalLockMetrics;
use lore_revision::lock::causal::transaction::Bounds;
use lore_revision::lock::util::assemble_resource_for_path;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::metadata::Metadata;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::scope::ScopeId;
use lore_revision::scope::default_scope_id;
use lore_revision::state::Content;
use lore_revision::state::LinkPin;
use lore_revision::state::Mark;
use lore_revision::state::NameChange;
use lore_revision::state::Rewrite;
use lore_revision::state::State;
use lore_revision::state::allow_all_repositories;
use lore_revision::test_util::in_memory;
use lore_server::auth::jwt::AuthorizationToken;
use lore_server::auth::jwt::ResourcePermission;
use lore_server::authnz::repository_authorizer::RawToken;
use lore_server::grpc::causal_lock::AcquireLimits;
use lore_server::grpc::causal_lock::CausalLockServiceParts;
use lore_server::grpc::causal_lock::LoreCausalLockService;
use lore_server::grpc::causal_lock::acquire::AcquireStream;
use lore_server::grpc::causal_lock::acquire::MAX_OWNER_BYTES;
use lore_server::grpc::causal_lock::acquire::NOTIFIED_BYTES;
use lore_server::grpc::causal_lock::acquire::NOTIFIED_LOCKS;
use lore_server::grpc::causal_lock::acquire::NotificationPart;
use lore_server::grpc::causal_lock::acquire::WALK_PATH_BYTES;
use lore_server::grpc::get_write_token;
use lore_server::hooks::HookDispatcher;
use lore_server::lock::causal::CausalStore;
use lore_server::lock::causal::LocalCausalLockStore;
use lore_server::lock::store::LocalLockStore;
use lore_transport::grpc::REPOSITORY_ID_KEY;
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tonic::Code;
use tonic::Request;
use tonic::Status;
use tonic_types::StatusExt;

use super::push_protected::Tier;
use super::repository::v1::faulty_causal_store::Fault;
use super::repository::v1::faulty_causal_store::FaultyCausalStore;
use crate::notification::testing::MockNotificationSender;
use crate::store::test_support::store_repository_metadata;
use crate::store::test_support::test_store_create;
use crate::util::shared_read::Recorder;

mod call;
mod lock_hook;
mod moves;
mod paths;
mod service;
mod unlocked;

/// How long a test waits for the stream's next answer.
const ANSWER_WAIT: Duration = Duration::from_secs(30);

/// A `resource_locked` notification: the branch, the user and the resources.
type LockedNotice = (BranchId, String, Vec<LockResource>);

/// A notification sender that records each `resource_locked` it is sent, and the record.
fn recording_notifications() -> (MockNotificationSender, Arc<Mutex<Vec<LockedNotice>>>) {
    let sent: Arc<Mutex<Vec<LockedNotice>>> = Arc::default();
    let record = sent.clone();
    let mut notification = MockNotificationSender::new();
    notification
        .expect_resource_locked()
        .returning(move |_, branch, user, resources| {
            record
                .lock()
                .unwrap()
                .push((branch, user.to_string(), resources.to_vec()));
        });
    (notification, sent)
}

/// A repository holding one revision of `count` files, named `f<index>.bin`, on a branch whose
/// latest it is, with a causal lock store beside it. Its extension list makes the files
/// unmergeable.
struct Fixture {
    immutable: Arc<dyn lore_storage::ImmutableStore>,
    mutable: Arc<dyn lore_storage::MutableStore>,
    repository: RepositoryId,
    store: Arc<LocalCausalLockStore>,
    branch: BranchId,
    revision: Hash,
    /// Each file's id, node and path, in ascending order of file id.
    files: Vec<(Context, NodeID, String)>,
}

impl Fixture {
    async fn new(count: usize) -> Self {
        Self::below(count, &[]).await
    }

    /// [`Self::new`], with the files below the chain of directories `directories` names, the
    /// outermost first, so that each file's path is `directories` joined by `/`, then its name.
    async fn below(count: usize, directories: &[String]) -> Self {
        let (immutable, mutable, _) = test_store_create().await.expect("the stores open");
        let store = Arc::new(LocalCausalLockStore::new(
            Lease::default(),
            Clock::system(),
            CausalLockMetrics::new(&CausalLockInstrumentProvider),
        ));
        Self::over(immutable, mutable, store, count, directories).await
    }

    /// Another repository of `count` files in this fixture's stores.
    async fn beside(&self, count: usize) -> Self {
        Self::over(
            self.immutable.clone(),
            self.mutable.clone(),
            self.store.clone(),
            count,
            &[],
        )
        .await
    }

    /// [`Self::below`], in stores that may hold other repositories.
    async fn over(
        immutable: Arc<dyn lore_storage::ImmutableStore>,
        mutable: Arc<dyn lore_storage::MutableStore>,
        store: Arc<LocalCausalLockStore>,
        count: usize,
        directories: &[String],
    ) -> Self {
        let repository = RepositoryId::from(uuid::Uuid::now_v7());
        let fixture = Self {
            immutable,
            mutable,
            repository,
            store,
            branch: BranchId::default(),
            revision: Hash::default(),
            files: Vec::new(),
        };
        fixture.store_metadata("bin").await;
        let branch = fixture.create_branch("main").await;
        let writer = in_memory::repository_in(
            fixture.immutable.clone(),
            fixture.mutable.clone(),
            repository,
        );
        let state = State::new();
        let mut parent = ROOT_NODE;
        for directory in directories {
            parent = in_memory::add(
                &state,
                writer.clone(),
                parent,
                lore_revision::node::Node {
                    flags: NodeFlags::NoFlags.bits(),
                    mode: 0o755,
                    name_hash: lore_storage::hash::hash_string(directory),
                    ..Default::default()
                },
                directory,
            )
            .await;
        }
        let mut names = Vec::new();
        for index in 0..count {
            let name = format!("f{index}.bin");
            in_memory::add(
                &state,
                writer.clone(),
                parent,
                in_memory::file(&name),
                &name,
            )
            .await;
            names.push(
                directories
                    .iter()
                    .map(String::as_str)
                    .chain([name.as_str()])
                    .collect::<Vec<_>>()
                    .join("/"),
            );
        }
        let revision = in_memory::commit(&writer, &state, Hash::default(), branch).await;
        let mut fixture = Self {
            branch,
            revision,
            ..fixture
        };
        let state = in_memory::revision_state(&fixture.context(), revision).await;
        for name in names {
            let node = state
                .locate_node(fixture.context(), &name)
                .await
                .expect("the file is found")
                .own_node()
                .expect("the file is in the repository");
            let file = state
                .node(fixture.context(), node)
                .await
                .expect("the node reads")
                .address
                .context;
            fixture.files.push((file, node, name));
        }
        fixture.files.sort_by_key(|(file, _, _)| *file);
        fixture
    }

    /// Stores the repository's metadata, with `extensions` as its extension list.
    async fn store_metadata(&self, extensions: &str) {
        let mut metadata = Metadata::new();
        metadata
            .set_string(lore_revision::repository::CREATOR, "creator")
            .expect("the creator sets");
        metadata
            .set_string(lore_revision::metadata::repository::UNMERGEABLE, extensions)
            .expect("the extension list sets");
        store_repository_metadata(&self.context(), &metadata).await;
    }

    fn context(&self) -> Arc<RepositoryContext> {
        Arc::new(RepositoryContext::new_server_context(
            self.immutable.clone(),
            self.mutable.clone(),
            self.repository,
            allow_all_repositories(),
        ))
    }

    fn scope(&self) -> ScopeId {
        default_scope_id(self.repository)
    }

    fn key(&self, file: Context) -> Hash {
        entry_key(self.repository, self.scope(), file)
    }

    /// The entry key of `file` in the fixture's scope, with the file.
    fn file_key(&self, file: Context) -> FileKey {
        FileKey {
            key: self.key(file),
            file,
        }
    }

    async fn create_branch(&self, name: &str) -> BranchId {
        let branch = BranchId::from(uuid::Uuid::now_v7());
        branch::create(
            self.context(),
            &get_write_token(),
            branch,
            name,
            branch::default_category(),
            "creator",
            1,
            vec![],
            false,
            false,
        )
        .await
        .expect("the branch is created");
        branch
    }

    /// A branch named `name` in `scope`, at the fixture's revision.
    async fn branch_in_scope(&self, name: &str, scope: ScopeId) -> BranchId {
        let branch = BranchId::from(uuid::Uuid::now_v7());
        branch::create_record(
            self.context(),
            branch,
            name,
            branch::default_category(),
            "creator",
            1,
            vec![],
            Some(scope),
            self.revision,
            BranchLatestStatus::Convergent,
            Context::default(),
        )
        .await
        .expect("the branch is created in its scope");
        branch
    }

    /// A branch in the default scope whose latest is the fixture's revision.
    async fn another_branch(&self, name: &str) -> BranchId {
        let branch = self.create_branch(name).await;
        self.set_latest(branch, Hash::default(), self.revision)
            .await;
        branch
    }

    async fn set_latest(&self, branch: BranchId, previous: Hash, latest: Hash) {
        branch::store_latest(
            self.context(),
            branch,
            previous,
            latest,
            BranchLatestStatus::Convergent,
        )
        .await
        .expect("the latest stores");
    }

    /// Commits on the fixture's branch, branched off at the fixture's revision, one revision
    /// changing the first file, so that a chain latest it produced is on no line of the
    /// fixture's branch, numbered below the fixture's later revisions, and returns it.
    async fn revision_off_the_branch(&mut self) -> Hash {
        let (branch, revision) = (self.branch, self.revision);
        self.branch = self.create_branch("other").await;
        self.change_files(0..1, 1).await;
        let off = self.revision;
        (self.branch, self.revision) = (branch, revision);
        off
    }

    /// Commits on the fixture's branch one revision that `edit` makes to the branch's latest
    /// state, through a context on the fixture's stores.
    async fn edit_branch(&mut self, edit: impl AsyncFnOnce(&State, &Arc<RepositoryContext>)) {
        let writer = in_memory::repository_in(
            self.immutable.clone(),
            self.mutable.clone(),
            self.repository,
        );
        let state = in_memory::revision_state(&writer, self.revision).await;
        edit(&state, &writer).await;
        self.revision = in_memory::commit(&writer, &state, self.revision, self.branch).await;
    }

    /// Commits on the fixture's branch one revision changing the content of each file at
    /// `indices`, file `index` to the content `content + index`.
    async fn change_files(&mut self, indices: std::ops::Range<usize>, content: u64) {
        let files: Vec<_> = indices
            .map(|index| {
                let (file, node, _) = &self.files[index];
                ((*file, *node), content + index as u64)
            })
            .collect();
        self.edit_branch(async |state, writer| {
            for (file, content) in files {
                rewrite_content(state, writer, file, content).await;
            }
        })
        .await;
    }

    /// Seeds each file's chain latest with its content at the fixture's revision, marked with
    /// `off_protocol`, so each entry is caught up and keeps its chain's revision until the confirm.
    async fn seed_caught_up(&self, off_protocol: Option<OffProtocol>) {
        let state = in_memory::revision_state(&self.context(), self.revision).await;
        let mut seeds = Vec::with_capacity(self.files.len());
        for (file, node, _) in &self.files {
            let content = state
                .node(self.context(), *node)
                .await
                .expect("the node reads")
                .address
                .hash;
            seeds.push(Seed {
                key: self.key(*file),
                file: *file,
                latest: Latest {
                    revision: self.revision,
                    content,
                    deleted: None,
                    off_protocol,
                    kept: Kept::No,
                },
            });
        }
        self.store
            .set_if_absent(self.repository, self.scope(), &seeds)
            .await
            .expect("the chain latests seed");
    }

    /// Seeds file `index`'s chain latest with content its history never held, produced by the
    /// fixture's revision, so the caught-up check walks it and finds the branch behind.
    async fn seed_behind(&self, index: usize) {
        self.seed_behind_at(index, self.revision).await;
    }

    /// [`Self::seed_behind`], with the chain latest produced by `revision`, so the walk goes back
    /// as far as it.
    async fn seed_behind_at(&self, index: usize, revision: Hash) {
        let (file, _, _) = self.files[index];
        self.store
            .set_if_absent(
                self.repository,
                self.scope(),
                &[Seed {
                    key: self.key(file),
                    file,
                    latest: Latest {
                        revision,
                        content: Hash::from_u64(0xbad),
                        deleted: None,
                        off_protocol: None,
                        kept: Kept::No,
                    },
                }],
            )
            .await
            .expect("the chain latest seeds");
    }

    async fn holder(&self, index: usize) -> Option<lore_revision::lock::causal::LockHolder> {
        let key = self.key(self.files[index].0);
        CausalLockStore::holders(&*self.store, &[key])
            .await
            .expect("the holders read")
            .pop()
            .flatten()
    }

    fn parts(&self, causal: CausalStore) -> CausalLockServiceParts {
        CausalLockServiceParts {
            immutable_store: self.immutable.clone(),
            mutable_store: self.mutable.clone(),
            causal,
            legacy: None,
            notification: Arc::new(lore_server::notification::local::NotificationSender::default()),
            hook_dispatcher: Arc::new(HookDispatcher::empty()),
            authorizer: crate::util::test_support::allow_all_authorizer(),
            shutdown: CancellationToken::new(),
        }
    }

    fn service(&self) -> LoreCausalLockService {
        Self::service_with(
            self.parts(CausalStore::Local(self.store.clone())),
            AcquireLimits::default(),
        )
    }

    fn service_with(parts: CausalLockServiceParts, limits: AcquireLimits) -> LoreCausalLockService {
        LoreCausalLockService::new(parts, NonZeroUsize::new(64).unwrap(), limits)
    }

    fn open_message(&self, branch: BranchId) -> lock_v1::Open {
        lock_v1::Open {
            branch: Bytes::copy_from_slice(branch.data()),
            revision: Bytes::copy_from_slice(self.revision.data()),
            ..Default::default()
        }
    }

    /// The response stream of an acquisition whose client sends `messages`, all at once, and
    /// then closes its side, or the status it fails with before it answers.
    async fn raw(
        &self,
        service: &LoreCausalLockService,
        messages: Vec<Option<Msg>>,
    ) -> Result<AcquireStream, Status> {
        let requests = messages
            .into_iter()
            .map(|msg| Ok(lock_v1::AcquireRequest { msg }))
            .collect::<Vec<_>>();
        let mut request = Request::new(tokio_stream::iter(requests));
        request.metadata_mut().insert_bin(
            REPOSITORY_ID_KEY,
            tonic::metadata::BinaryMetadataValue::from_bytes(self.repository.data()),
        );
        Ok(service.acquire_from(request).await?.into_inner())
    }

    /// File `index`'s entry, as a message.
    fn entry_message(&self, index: usize) -> Msg {
        let (file, node, _) = &self.files[index];
        Msg::Entry(lock_v1::Entry {
            file_id: Bytes::copy_from_slice(file.data()),
            node_id: *node,
        })
    }

    /// Opens an acquisition on `branch` as the caller `request` describes.
    async fn open(
        &self,
        service: &LoreCausalLockService,
        open: lock_v1::Open,
        caller: impl FnOnce(
            Request<ReceiverStream<Result<lock_v1::AcquireRequest, Status>>>,
        ) -> Request<ReceiverStream<Result<lock_v1::AcquireRequest, Status>>>,
    ) -> Result<Client, Status> {
        let (requests, received) = mpsc::channel(self.files.len() + 8);
        requests
            .send(Ok(lock_v1::AcquireRequest {
                msg: Some(Msg::Open(open)),
            }))
            .await
            .expect("Open is queued");
        let mut request = Request::new(ReceiverStream::new(received));
        request.metadata_mut().insert_bin(
            REPOSITORY_ID_KEY,
            tonic::metadata::BinaryMetadataValue::from_bytes(self.repository.data()),
        );
        let responses = service.acquire_from(caller(request)).await?.into_inner();
        let mut client = Client {
            requests,
            responses,
            transaction: Bytes::new(),
            not_taken: Vec::new(),
        };
        match client.next().await {
            Ok(Answer::Opened(opened)) => client.transaction = opened.transaction_id,
            other => panic!("the stream opens with Opened, not {other:?}"),
        }
        Ok(client)
    }

    async fn open_on(&self, service: &LoreCausalLockService, branch: BranchId) -> Client {
        self.open(service, self.open_message(branch), |request| request)
            .await
            .expect("the acquisition opens")
    }

    /// Sends file `index`'s entry.
    async fn entry(&self, client: &Client, index: usize) {
        client.send(self.entry_message(index)).await;
    }
}

/// Gives the file `file`, the node `node` in `state`, the content `content`, staged as a modify.
async fn rewrite_content(
    state: &State,
    writer: &Arc<RepositoryContext>,
    (file, node): (Context, NodeID),
    content: u64,
) {
    state
        .node_rewrite(
            writer,
            node,
            &Content {
                mode: 0o644,
                size: 11,
                address: lore_base::types::Address {
                    hash: Hash::from_u64(content),
                    context: file,
                },
            },
            Rewrite::Plain,
        )
        .await
        .expect("the file changes");
    state
        .node_mark(
            writer,
            node,
            Mark::staged_and_dirty(NodeFlags::StagedModify, NodeFlags::DirtyModify),
        )
        .await
        .expect("the change is staged");
}

/// Adds an empty directory `name` under the root of `state`, answering its node.
async fn add_directory(state: &State, writer: &Arc<RepositoryContext>, name: &str) -> NodeID {
    in_memory::add(
        state,
        writer.clone(),
        ROOT_NODE,
        lore_revision::node::Node {
            flags: NodeFlags::NoFlags.bits(),
            mode: 0o755,
            name_hash: lore_storage::hash::hash_string(name),
            ..Default::default()
        },
        name,
    )
    .await
}

/// Adds a link named `linked` under the root of `state`, to `revision` of the repository `linked` on
/// its branch `branch`, answering its node.
async fn add_link(
    state: &State,
    writer: &Arc<RepositoryContext>,
    linked: RepositoryId,
    branch: BranchId,
    revision: Hash,
) -> NodeID {
    let link = state
        .node_add(
            writer.clone(),
            ROOT_NODE,
            lore_revision::node::Node {
                flags: NodeFlags::Link.bits(),
                child: ROOT_NODE,
                address: lore_base::types::Address {
                    hash: revision,
                    context: linked.into(),
                },
                name_hash: lore_storage::hash::hash_string("linked"),
                ..Default::default()
            },
            "linked",
        )
        .await
        .expect("the link is added");
    state
        .link_add(
            writer.clone(),
            linked,
            branch,
            revision,
            link,
            LinkFlags::NoFlags,
        )
        .await
        .expect("the link registers");
    link
}

/// Moves the node `node` of `state` under `parent` as `name`, staged as a move.
async fn move_node(
    state: &State,
    writer: &Arc<RepositoryContext>,
    node: NodeID,
    parent: NodeID,
    name: &str,
) {
    let moved = Mark::staged_and_dirty(NodeFlags::StagedMove, NodeFlags::DirtyMove);
    state
        .node_move(
            writer.clone(),
            node,
            parent,
            NameChange::Rename(name),
            moved,
        )
        .await
        .expect("the node moves");
    state
        .node_mark_destination(writer, parent, moved)
        .await
        .expect("the destination is marked");
}

/// `request`, from `user` holding `actions` on `repository` in a token the resource grants
/// authorizer reads.
fn as_user<T>(
    mut request: Request<T>,
    repository: RepositoryId,
    user: &str,
    actions: &[&str],
) -> Request<T> {
    request.extensions_mut().insert(AuthorizationToken {
        user_id: user.into(),
        resources: Some(vec![ResourcePermission {
            resource_id: format!("urc-{repository}"),
            permission: actions.iter().map(ToString::to_string).collect(),
        }]),
        ..Default::default()
    });
    request
        .extensions_mut()
        .insert(RawToken("raw.jwt".to_string()));
    request
}

/// The client side of one `Acquire` stream.
struct Client {
    requests: mpsc::Sender<Result<lock_v1::AcquireRequest, Status>>,
    responses: AcquireStream,
    transaction: Bytes,
    /// The `NotTaken` batches [`Client::confirmed`] read, in the order they arrived.
    not_taken: Vec<lock_v1::NotTaken>,
}

impl Client {
    async fn send(&self, msg: Msg) {
        self.requests
            .send(Ok(lock_v1::AcquireRequest { msg: Some(msg) }))
            .await
            .expect("the message is queued");
    }

    async fn end_of_entries(&self) {
        self.send(Msg::EndOfEntries(lock_v1::EndOfEntries {})).await;
    }

    async fn confirm(&self) {
        self.send(Msg::Confirm(lock_v1::Confirm {})).await;
    }

    /// The stream's next answer, or the status it failed with.
    async fn next(&mut self) -> Result<Answer, Status> {
        let answer = tokio::time::timeout(ANSWER_WAIT, self.responses.next())
            .await
            .expect("the stream answers in time")
            .expect("the stream hasn't ended")?;
        Ok(answer.msg.expect("the answer names a message"))
    }

    async fn result(&mut self) -> lock_v1::EntryResult {
        match self.next().await {
            Ok(Answer::Result(result)) => result,
            other => panic!("expected a result, not {other:?}"),
        }
    }

    /// The results up to `Confirmed`, and `Confirmed`, keeping the `NotTaken` batches between them
    /// in `not_taken`. No result follows a batch.
    async fn confirmed(&mut self) -> (Vec<lock_v1::EntryResult>, lock_v1::Confirmed) {
        let mut results = Vec::new();
        loop {
            match self.next().await {
                Ok(Answer::Result(result)) if self.not_taken.is_empty() => results.push(result),
                Ok(Answer::NotTaken(batch)) => self.not_taken.push(batch),
                Ok(Answer::Confirmed(confirmed)) => return (results, confirmed),
                other => panic!("expected a result, NotTaken or Confirmed, not {other:?}"),
            }
        }
    }

    /// The status the stream fails with, after any results.
    async fn failure(&mut self) -> Status {
        loop {
            match self.next().await {
                Ok(Answer::Result(_)) => {}
                Ok(other) => panic!("expected the stream to fail, not {other:?}"),
                Err(status) => return status,
            }
        }
    }

    /// Whether the stream ends with no further answer.
    async fn ends(&mut self) -> bool {
        tokio::time::timeout(ANSWER_WAIT, self.responses.next())
            .await
            .expect("the stream ends in time")
            .is_none()
    }
}

fn outcome(result: &lock_v1::EntryResult) -> Outcome {
    result.outcome()
}

fn file_of(fixture: &Fixture, index: usize) -> Bytes {
    Bytes::copy_from_slice(fixture.files[index].0.data())
}

/// The reason and field of the `ErrorInfo` `status` carries in the `lore.error.v1` domain.
fn error_info(status: &Status) -> (String, String) {
    error_info_entry(status, "field")
}

/// The reason and the metadata entry `key` of the `ErrorInfo` `status` carries in the
/// `lore.error.v1` domain.
fn error_info_entry(status: &Status, key: &str) -> (String, String) {
    let info = status
        .get_error_details()
        .error_info()
        .cloned()
        .expect("the status carries an ErrorInfo");
    assert_eq!(info.domain, "lore.error.v1");
    assert!(
        ![32, 48].contains(&status.details().len()),
        "the details never read as a branch latest or an address"
    );
    (
        info.reason,
        info.metadata.get(key).cloned().unwrap_or_default(),
    )
}

async fn run<F: Future<Output = ()>>(test: impl FnOnce() -> F) {
    let execution =
        lore_server::util::setup_execution("test", String::default(), String::default());
    LORE_CONTEXT.scope(execution, test()).await;
}

/// The bounds of a transaction that gives up after `limit` backoffs, each of about a millisecond, or
/// at the default deadline where that passes first.
///
/// A backoff starts only once an attempt has met another transaction's reservation, so a
/// transaction whose backoffs run out gives up with that entry waiting. One that gives up at a
/// deadline may have met none in its last attempt.
fn bounds_retrying(limit: usize) -> Bounds {
    Bounds {
        backoff: lore_base::retry::retry(1, 1, limit),
        ..Bounds::default()
    }
}

/// Waits until `condition` holds.
async fn until<F: Future<Output = bool>>(mut condition: impl FnMut() -> F) {
    tokio::time::timeout(ANSWER_WAIT, async {
        while !condition().await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the condition holds in time");
}

#[tokio::test(flavor = "multi_thread")]
async fn every_entry_is_granted_and_confirmed_as_a_lock_of_the_branch() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let service = fixture.service();
        let mut client = fixture.open_on(&service, fixture.branch).await;
        for index in 0..3 {
            fixture.entry(&client, index).await;
        }
        client.confirm().await;
        let (results, confirmed) = client.confirmed().await;
        assert_eq!(results.len(), 3);
        assert!(
            results
                .iter()
                .all(|result| outcome(result) == Outcome::Granted)
        );
        assert_eq!(confirmed.granted, 3);
        assert_eq!(confirmed.not_confirmed_count, 0);
        assert!(client.not_taken.is_empty(), "no empty batch is sent");
        for index in 0..3 {
            let holder = fixture.holder(index).await.expect("the file is locked");
            assert!(holder.confirmed);
            assert_eq!(holder.branch, fixture.branch);
            assert_eq!(holder.transaction.as_bytes()[..], client.transaction[..]);
        }
        assert!(client.ends().await);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn entries_in_file_id_order_are_taken_whatever_the_order_of_their_entry_keys() {
    run(|| async {
        let fixture = Fixture::new(8).await;
        assert!(
            fixture
                .files
                .windows(2)
                .any(|pair| fixture.key(pair[0].0) > fixture.key(pair[1].0)),
            "the files' order by id isn't their order by entry key"
        );
        let service = fixture.service();
        let mut client = fixture.open_on(&service, fixture.branch).await;
        for index in 0..fixture.files.len() {
            fixture.entry(&client, index).await;
        }
        client.confirm().await;
        let (results, confirmed) = client.confirmed().await;
        assert!(
            results
                .iter()
                .all(|result| outcome(result) == Outcome::Granted)
        );
        assert_eq!(confirmed.granted as usize, fixture.files.len());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_entry_whose_file_id_doesn_t_sort_above_its_predecessor_s_fails_the_stream() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let service = fixture.service();
        for repeated in [0, 1] {
            let mut client = fixture.open_on(&service, fixture.branch).await;
            fixture.entry(&client, 1).await;
            assert_eq!(outcome(&client.result().await), Outcome::Granted);
            fixture.entry(&client, repeated).await;
            let status = client.failure().await;
            assert_eq!(status.code(), Code::FailedPrecondition);
            assert_eq!(
                error_info(&status),
                (
                    ErrorReason::KeyOrder.as_str_name().to_string(),
                    "file_id".to_string()
                )
            );
            until(|| async { fixture.holder(1).await.is_none() }).await;
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_entry_after_end_of_entries_fails_the_stream() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let service = fixture.service();
        let mut client = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&client, 0).await;
        client.end_of_entries().await;
        fixture.entry(&client, 1).await;
        let status = client.failure().await;
        assert_eq!(status.code(), Code::FailedPrecondition);
        assert_eq!(
            error_info(&status),
            (
                ErrorReason::EntryAfterEnd.as_str_name().to_string(),
                String::new()
            )
        );
    })
    .await;
}

/// A service over `fixture`'s store whose streams take at most two entries, recording in
/// `recorder`.
fn capped_service(fixture: &Fixture, recorder: &Recorder) -> LoreCausalLockService {
    LoreCausalLockService::with_instruments(
        fixture.parts(CausalStore::Local(fixture.store.clone())),
        NonZeroUsize::new(4).unwrap(),
        AcquireLimits {
            max_entries: NonZeroU32::new(2).unwrap(),
            ..AcquireLimits::default()
        },
        recorder,
    )
}

/// Asserts that `status` is the refusal of a stream past a cap of two entries, as a client reads
/// it.
fn assert_refused_at_a_cap_of_two(status: &Status) {
    assert_eq!(status.code(), Code::ResourceExhausted);
    assert!(matches!(
        lore_transport::error::entry_cap(status),
        Some(Ok(2))
    ));
    assert_eq!(
        error_info_entry(status, "cap"),
        (
            ErrorReason::EntryCap.as_str_name().to_string(),
            "2".to_string()
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_undeclared_stream_is_refused_at_its_first_entry_past_the_cap_and_holds_nothing() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let recorder = Recorder::new();
        let service = capped_service(&fixture, &recorder);
        let mut client = fixture.open_on(&service, fixture.branch).await;
        for index in 0..3 {
            fixture.entry(&client, index).await;
        }
        assert_refused_at_a_cap_of_two(&client.failure().await);
        for index in 0..3 {
            until(|| async { fixture.holder(index).await.is_none() }).await;
        }
        until(|| async {
            recorder.length_count_by("test.acquire.transaction", "cap")
                == vec![("entries".to_string(), 1)]
        })
        .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_declared_count_over_the_cap_is_refused_at_open_with_nothing_reserved() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let recorder = Recorder::new();
        let service = capped_service(&fixture, &recorder);
        let declaring = |entry_count| lock_v1::Open {
            entry_count,
            ..fixture.open_message(fixture.branch)
        };
        let refused = fixture
            .open(&service, declaring(3), |request| request)
            .await
            .err()
            .expect("the stream is refused at Open");
        assert_refused_at_a_cap_of_two(&refused);
        assert_eq!(
            recorder.length_count_by("test.acquire.transaction", "cap"),
            vec![("entries".to_string(), 1)]
        );
        for index in 0..3 {
            assert!(fixture.holder(index).await.is_none());
        }
        let mut client = fixture
            .open(&service, declaring(2), |request| request)
            .await
            .expect("a stream at the cap opens");
        for index in 0..2 {
            fixture.entry(&client, index).await;
        }
        client.confirm().await;
        assert_eq!(client.confirmed().await.1.granted, 2);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_past_the_concurrent_stream_cap_is_refused_at_open() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let recorder = Recorder::new();
        let service = LoreCausalLockService::with_instruments(
            fixture.parts(CausalStore::Local(fixture.store.clone())),
            NonZeroUsize::new(1).unwrap(),
            AcquireLimits::default(),
            &recorder,
        );
        let (silent, received) = mpsc::channel::<Result<lock_v1::AcquireRequest, Status>>(1);
        let mut request = Request::new(ReceiverStream::new(received));
        request.metadata_mut().insert_bin(
            REPOSITORY_ID_KEY,
            tonic::metadata::BinaryMetadataValue::from_bytes(fixture.repository.data()),
        );
        let waiting = lore_base::lore_spawn!({
            let service = service.clone();
            async move { service.acquire_from(request).await.map(drop) }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        let first = fixture.open_on(&service, fixture.branch).await;
        assert!(
            !waiting.is_finished(),
            "a stream that hasn't sent Open holds no place"
        );
        let refused = fixture
            .raw(
                &service,
                vec![
                    Some(Msg::Open(fixture.open_message(fixture.branch))),
                    Some(fixture.entry_message(0)),
                ],
            )
            .await
            .err()
            .expect("the second stream is refused");
        assert_eq!(refused.code(), Code::ResourceExhausted);
        assert!(
            refused.get_error_details().error_info().is_none(),
            "the refusal carries no reason, as a throttle"
        );
        assert!(fixture.holder(0).await.is_none());
        assert_eq!(
            recorder.length_count_by("test.acquire.transaction", "cap"),
            vec![("streams".to_string(), 1)]
        );
        drop((first, silent));
        assert!(waiting.await.is_ok_and(|opened| opened.is_err()));
        until(|| async {
            fixture
                .open(&service, fixture.open_message(fixture.branch), |request| {
                    request
                })
                .await
                .is_ok()
        })
        .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn open_takes_the_access_a_push_to_the_branch_takes() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.authorizer = Tier::Resource.authorizer();
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let repository = fixture.repository;
        let open = |actions: &'static [&'static str]| {
            fixture.open(
                &service,
                fixture.open_message(fixture.branch),
                move |request| as_user(request, repository, "alice", actions),
            )
        };
        assert_eq!(
            open(&["read"]).await.err().map(|status| status.code()),
            Some(Code::PermissionDenied)
        );
        assert!(open(&["read", "write"]).await.is_ok());
        branch::protect(fixture.context(), fixture.branch)
            .await
            .expect("the branch is protected");
        assert_eq!(
            open(&["read", "write"])
                .await
                .err()
                .map(|status| status.code()),
            Some(Code::PermissionDenied)
        );
        assert!(open(&["read", "push-protected"]).await.is_ok());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn overriding_indeterminate_or_naming_the_owner_takes_owner_or_admin() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.authorizer = Tier::Resource.authorizer();
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let repository = fixture.repository;
        let overriding = lock_v1::Open {
            override_indeterminate: true,
            ..fixture.open_message(fixture.branch)
        };
        let naming = lock_v1::Open {
            owner: "bob".into(),
            ..fixture.open_message(fixture.branch)
        };
        let naming_itself = lock_v1::Open {
            owner: "alice".into(),
            ..fixture.open_message(fixture.branch)
        };
        assert!(
            fixture
                .open(&service, naming_itself, move |request| {
                    as_user(request, repository, "alice", &["read", "write"])
                })
                .await
                .is_ok(),
            "a caller names itself without a role"
        );
        for open in [overriding, naming] {
            for (actions, opens) in [
                (&["read", "write"][..], false),
                (&["read", "write", "owner"][..], true),
                (&["read", "write", "admin"][..], true),
            ] {
                let opened = fixture
                    .open(&service, open.clone(), move |request| {
                        as_user(request, repository, "alice", actions)
                    })
                    .await;
                match opened {
                    Ok(_) => assert!(opens, "{actions:?} opens"),
                    Err(status) => {
                        assert!(!opens, "{actions:?} is refused: {status:?}");
                        assert_eq!(status.code(), Code::PermissionDenied);
                    }
                }
            }
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_owner_open_names_holds_the_locks_and_an_empty_owner_is_the_caller() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.authorizer = Tier::Resource.authorizer();
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let repository = fixture.repository;
        for (index, (role, owner, holder)) in [
            ("admin", "bob", "bob"),
            ("owner", "carol", "carol"),
            ("write", "", "alice"),
        ]
        .into_iter()
        .enumerate()
        {
            let open = lock_v1::Open {
                owner: owner.into(),
                ..fixture.open_message(fixture.branch)
            };
            let mut client = fixture
                .open(&service, open, move |request| {
                    as_user(request, repository, "alice", &["read", "write", role])
                })
                .await
                .expect("the acquisition opens");
            fixture.entry(&client, index).await;
            client.confirm().await;
            assert_eq!(client.confirmed().await.1.granted, 1);
            assert_eq!(
                &*fixture
                    .holder(index)
                    .await
                    .expect("the file is locked")
                    .owner,
                holder
            );
        }
    })
    .await;
}

/// Locks file 0 on `branch` for `user` through `service`.
async fn lock_for(
    fixture: &Fixture,
    service: &LoreCausalLockService,
    branch: BranchId,
    user: &'static str,
) {
    lock_files_for(fixture, service, branch, user, 0..1).await;
}

/// Takes the locks of the files at `indices` for `branch` and `user`.
async fn lock_files_for(
    fixture: &Fixture,
    service: &LoreCausalLockService,
    branch: BranchId,
    user: &'static str,
    indices: std::ops::Range<usize>,
) {
    let repository = fixture.repository;
    let mut client = fixture
        .open(service, fixture.open_message(branch), move |request| {
            as_user(request, repository, user, &["read", "write"])
        })
        .await
        .expect("the acquisition opens");
    let count = indices.len() as u32;
    for index in indices {
        fixture.entry(&client, index).await;
    }
    client.confirm().await;
    assert_eq!(client.confirmed().await.1.granted, count);
}

/// The result of an acquisition of file 0 opened with `open` by `user` holding `actions`, and
/// what its confirm granted.
async fn acquire_as(
    fixture: &Fixture,
    service: &LoreCausalLockService,
    open: lock_v1::Open,
    user: &'static str,
    actions: &'static [&'static str],
) -> (lock_v1::EntryResult, u32) {
    let repository = fixture.repository;
    let mut client = fixture
        .open(service, open, move |request| {
            as_user(request, repository, user, actions)
        })
        .await
        .expect("the acquisition opens");
    fixture.entry(&client, 0).await;
    client.confirm().await;
    let (mut results, confirmed) = client.confirmed().await;
    (
        results.pop().expect("the entry has a result"),
        confirmed.granted,
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lock_another_branch_holds_is_contention_naming_it() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.authorizer = Tier::Resource.authorizer();
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let other = fixture.another_branch("other").await;
        lock_for(&fixture, &service, other, "alice").await;
        let (result, granted) = acquire_as(
            &fixture,
            &service,
            fixture.open_message(fixture.branch),
            "alice",
            &["read", "write"],
        )
        .await;
        assert_eq!(outcome(&result), Outcome::Contention);
        assert_eq!(result.holder, Bytes::copy_from_slice(other.data()));
        assert_eq!(result.holder_owner, "alice");
        assert_eq!(granted, 0);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lock_the_branch_holds_for_another_user_is_contention_unless_the_caller_acts_for_them() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.authorizer = Tier::Resource.authorizer();
        let service = Fixture::service_with(parts, AcquireLimits::default());
        lock_for(&fixture, &service, fixture.branch, "alice").await;

        let (result, _) = acquire_as(
            &fixture,
            &service,
            fixture.open_message(fixture.branch),
            "bob",
            &["read", "write"],
        )
        .await;
        assert_eq!(outcome(&result), Outcome::Contention);
        assert_eq!(result.holder_owner, "alice");
        assert!(!result.already_held);
        assert!(result.scope_id.is_empty());

        for actions in [
            &["read", "write", "owner"][..],
            &["read", "write", "admin"][..],
            &["read", "write", "conclude-on-behalf"][..],
        ] {
            let (result, granted) = acquire_as(
                &fixture,
                &service,
                fixture.open_message(fixture.branch),
                "carol",
                actions,
            )
            .await;
            assert_eq!(outcome(&result), Outcome::Granted, "{actions:?}");
            assert!(result.already_held, "{actions:?}");
            assert_eq!(granted, 0, "the session already held confirms nothing new");
        }
        let (result, _) = acquire_as(
            &fixture,
            &service,
            fixture.open_message(fixture.branch),
            "alice",
            &["read", "write"],
        )
        .await;
        assert_eq!(outcome(&result), Outcome::Granted);
        let holder = fixture.holder(0).await.expect("the lock stays held");
        assert_eq!(&*holder.owner, "alice");
        assert!(holder.confirmed);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn naming_another_owner_on_a_lock_the_branch_holds_for_another_user_is_contention_naming_it()
{
    run(|| async {
        let fixture = Fixture::new(1).await;
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.authorizer = Tier::Resource.authorizer();
        let service = Fixture::service_with(parts, AcquireLimits::default());
        lock_for(&fixture, &service, fixture.branch, "alice").await;
        let held = fixture.holder(0).await.expect("the file is locked");

        let open = lock_v1::Open {
            owner: "bob".into(),
            ..fixture.open_message(fixture.branch)
        };
        let (result, granted) = acquire_as(
            &fixture,
            &service,
            open,
            "carol",
            &["read", "write", "admin"],
        )
        .await;
        assert_eq!(outcome(&result), Outcome::Contention);
        assert_eq!(result.holder, Bytes::copy_from_slice(fixture.branch.data()));
        assert_eq!(result.holder_owner, "alice");
        assert!(!result.already_held);
        assert_eq!(granted, 0);
        assert_eq!(fixture.holder(0).await, Some(held), "nothing is written");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn without_another_owner_a_caller_who_acts_for_the_lock_user_is_granted_already_held() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.authorizer = Tier::Resource.authorizer();
        let service = Fixture::service_with(parts, AcquireLimits::default());
        lock_for(&fixture, &service, fixture.branch, "alice").await;

        for (owner, actions) in [
            ("", &["read", "write", "conclude-on-behalf"][..]),
            ("carol", &["read", "write", "admin"][..]),
        ] {
            let open = lock_v1::Open {
                owner: owner.into(),
                ..fixture.open_message(fixture.branch)
            };
            let (result, granted) = acquire_as(&fixture, &service, open, "carol", actions).await;
            assert_eq!(outcome(&result), Outcome::Granted, "{owner:?} {actions:?}");
            assert!(result.already_held, "{owner:?} {actions:?}");
            assert_eq!(granted, 0);
        }
        assert_eq!(
            &*fixture.holder(0).await.expect("the lock stays held").owner,
            "alice"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lock_the_branch_holds_for_the_caller_is_granted_already_held_and_written_nothing() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.authorizer = Tier::Resource.authorizer();
        let service = Fixture::service_with(parts, AcquireLimits::default());
        lock_for(&fixture, &service, fixture.branch, "alice").await;
        let held = fixture.holder(0).await.expect("the file is locked");

        let (result, granted) = acquire_as(
            &fixture,
            &service,
            fixture.open_message(fixture.branch),
            "alice",
            &["read", "write"],
        )
        .await;
        assert_eq!(outcome(&result), Outcome::Granted);
        assert!(result.already_held);
        assert!(result.scope_id.is_empty());
        assert_eq!(granted, 0);
        assert_eq!(fixture.holder(0).await, Some(held), "nothing is written");
    })
    .await;
}

/// The original lock service's store, counting the queries it answers by path hash, and answering
/// whether a repository holds a lock after `delay`.
#[derive(Default)]
struct CountingLockStore {
    inner: LocalLockStore,
    by_path: AtomicUsize,
    delay: Duration,
}

#[async_trait::async_trait]
impl LockStore for CountingLockStore {
    async fn lock_resources(
        &self,
        owner_id: &str,
        repository: RepositoryId,
        resources: &[LockResource],
    ) -> Result<Vec<lore_base::types::LockData>, lore_revision::lock::LockError> {
        self.inner
            .lock_resources(owner_id, repository, resources)
            .await
    }

    async fn query_locks(
        &self,
        query: lore_revision::lock::LockQuery,
    ) -> Result<Vec<lore_base::types::LockData>, lore_revision::lock::LockError> {
        if let lore_revision::lock::LockQuery::HashRepository(..) = query {
            self.by_path.fetch_add(1, Ordering::Relaxed);
        }
        self.inner.query_locks(query).await
    }

    async fn holds_any(
        &self,
        repository: RepositoryId,
    ) -> Result<bool, lore_revision::lock::LockError> {
        tokio::time::sleep(self.delay).await;
        self.inner.holds_any(repository).await
    }

    async fn check_locks_status(
        &self,
        repository: RepositoryId,
        resources: &[LockResource],
    ) -> Result<Vec<lore_base::types::LockData>, lore_revision::lock::LockError> {
        self.inner.check_locks_status(repository, resources).await
    }

    async fn unlock_resources(
        &self,
        owner_id: &str,
        validate_user: bool,
        repository: RepositoryId,
        resources: &[LockResource],
    ) -> Result<Vec<LockResource>, lore_revision::lock::LockError> {
        self.inner
            .unlock_resources(owner_id, validate_user, repository, resources)
            .await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn entries_read_no_path_where_the_original_lock_service_holds_no_lock_in_the_repository() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let legacy = Arc::new(CountingLockStore::default());
        legacy
            .lock_resources(
                "dave",
                RepositoryId::from(uuid::Uuid::now_v7()),
                &[assemble_resource_for_path(
                    &fixture.files[0].2,
                    fixture.branch,
                )],
            )
            .await
            .expect("a lock in another repository is taken");
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.legacy = Some(legacy.clone() as Arc<dyn LockStore>);
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let mut client = fixture.open_on(&service, fixture.branch).await;
        for index in 0..2 {
            fixture.entry(&client, index).await;
        }
        client.confirm().await;
        assert_eq!(client.confirmed().await.1.granted, 2);
        assert_eq!(legacy.by_path.load(Ordering::Relaxed), 0);

        legacy
            .lock_resources(
                "dave",
                fixture.repository,
                &[assemble_resource_for_path("elsewhere.bin", fixture.branch)],
            )
            .await
            .expect("a lock on another path of the repository is taken");
        let mut client = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&client, 2).await;
        client.confirm().await;
        assert_eq!(client.confirmed().await.1.granted, 1);
        assert_eq!(
            legacy.by_path.load(Ordering::Relaxed),
            1,
            "a repository holding a lock has each entry's path read"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lock_the_original_lock_service_holds_in_the_scope_denies_and_is_named() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let legacy = Arc::new(LocalLockStore::default());
        let other = fixture.another_branch("other").await;
        legacy
            .lock_resources(
                "dave",
                fixture.repository,
                &[assemble_resource_for_path(&fixture.files[0].2, other)],
            )
            .await
            .expect("the legacy lock is taken");
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.legacy = Some(legacy as Arc<dyn LockStore>);
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let mut client = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&client, 0).await;
        fixture.entry(&client, 1).await;
        client.confirm().await;
        let (results, confirmed) = client.confirmed().await;
        let denied = results
            .iter()
            .find(|result| result.file_id == file_of(&fixture, 0))
            .expect("file 0 has a result");
        assert_eq!(outcome(denied), Outcome::Contention);
        assert_eq!(denied.holder, Bytes::copy_from_slice(other.data()));
        assert_eq!(denied.holder_owner, "dave");
        assert_eq!(confirmed.granted, 1);
        assert!(
            fixture.holder(0).await.is_none(),
            "the denied reservation is cancelled"
        );
        assert!(fixture.holder(1).await.is_some());
    })
    .await;
}

/// Where the original lock service holds each entry's path on many branches, two of them in the
/// stream's scope, a round of every entry, all sent before the stream starts, holds one query's
/// locks at a time, not every entry's, and denies each entry naming the first lock's holder in the
/// scope, whichever lock that is.
#[tokio::test(flavor = "multi_thread")]
async fn a_round_holds_one_query_s_legacy_locks_at_a_time_and_names_each_entry_s_holder() {
    run(|| async {
        const LOCKS: usize = 12;
        let fixture = Fixture::new(3).await;
        let elsewhere = ScopeId::from(uuid::Uuid::now_v7());
        let legacy = Arc::new(LocalLockStore::default());
        let in_scope = fixture.another_branch("in-scope").await;
        let also_in_scope = fixture.another_branch("also-in-scope").await;
        let mut holders = Vec::with_capacity(LOCKS);
        for at in 0..LOCKS - 2 {
            holders.push(
                fixture
                    .branch_in_scope(&format!("elsewhere{at}"), elsewhere)
                    .await,
            );
        }
        holders.insert(5, in_scope);
        holders.push(also_in_scope);
        for file in 0..3 {
            for (at, branch) in holders.iter().enumerate() {
                legacy
                    .lock_resources(
                        &format!("user{file}-{at}"),
                        fixture.repository,
                        &[assemble_resource_for_path(&fixture.files[file].2, *branch)],
                    )
                    .await
                    .expect("the legacy lock is taken");
            }
        }
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.legacy = Some(legacy as Arc<dyn LockStore>);
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let mut messages = vec![Some(Msg::Open(fixture.open_message(fixture.branch)))];
        messages.extend((0..3).map(|file| Some(fixture.entry_message(file))));
        messages.push(Some(Msg::Confirm(lock_v1::Confirm {})));
        let mut responses = fixture
            .raw(&service, messages)
            .await
            .expect("the acquisition opens");
        let mut results = Vec::new();
        loop {
            let answer = tokio::time::timeout(ANSWER_WAIT, responses.next())
                .await
                .expect("the stream answers in time")
                .expect("the stream answers")
                .expect("the stream doesn't fail");
            match answer.msg {
                Some(Answer::Result(result)) => results.push(result),
                Some(Answer::Confirmed(_)) => break,
                _ => {}
            }
        }
        for file in 0..3 {
            let denied = results
                .iter()
                .find(|result| result.file_id == file_of(&fixture, file))
                .expect("each file has a result");
            assert_eq!(outcome(denied), Outcome::Contention);
            assert_eq!(denied.holder, Bytes::copy_from_slice(in_scope.data()));
            assert_eq!(denied.holder_owner, format!("user{file}-5"));
        }
        assert_eq!(service.peak_legacy_locks(), LOCKS);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_branch_in_another_scope_reserves_there_and_meets_no_legacy_lock_of_the_default_scope() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let scope = ScopeId::from(uuid::Uuid::now_v7());
        let scoped = fixture.branch_in_scope("scoped", scope).await;
        let legacy = Arc::new(LocalLockStore::default());
        legacy
            .lock_resources(
                "dave",
                fixture.repository,
                &[assemble_resource_for_path(
                    &fixture.files[0].2,
                    fixture.branch,
                )],
            )
            .await
            .expect("the legacy lock is taken");
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.legacy = Some(legacy as Arc<dyn LockStore>);
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let mut client = fixture.open_on(&service, scoped).await;
        fixture.entry(&client, 0).await;
        assert_eq!(outcome(&client.result().await), Outcome::Granted);
        client.confirm().await;
        assert_eq!(client.confirmed().await.1.granted, 1);
        let file = fixture.files[0].0;
        let held = CausalLockStore::holders(
            &*fixture.store,
            &[
                entry_key(fixture.repository, scope, file),
                fixture.key(file),
            ],
        )
        .await
        .expect("the holders read");
        assert_eq!(
            held[0].as_ref().map(|lock| lock.branch),
            Some(scoped),
            "the lock is keyed in the branch's scope"
        );
        assert!(held[1].is_none(), "the default scope holds no lock");
    })
    .await;
}

/// A transaction that yields to an older one reserves its entries again under its id, and sends a
/// new result for each entry whose outcome the retry changes, and for no other.
///
/// Each retry reserves both files at the same time, and the retry that settles can read file 0
/// before its chain latest is seeded and file 1 after the older transaction's confirm, leaving file
/// 0's outcome as it was. So the older one confirms only once a reservation of file 0 has found the
/// seeded chain latest.
#[tokio::test(flavor = "multi_thread")]
async fn a_newer_transaction_retries_under_its_id_and_sends_each_outcome_its_retry_changes() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let store = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::slow_reserve(Duration::ZERO),
        });
        let service = Fixture::service_with(
            fixture.parts(CausalStore::Plugin(store.clone())),
            AcquireLimits::default(),
        );
        let other = fixture.another_branch("other").await;
        let mut older = fixture.open_on(&service, other).await;
        fixture.entry(&older, 1).await;
        assert_eq!(outcome(&older.result().await), Outcome::Granted);

        let mut newer = fixture.open_on(&service, fixture.branch).await;
        assert!(older.transaction < newer.transaction);
        fixture.entry(&newer, 0).await;
        fixture.entry(&newer, 1).await;
        until(|| async { store.completed_reservations() >= 3 }).await;
        fixture.seed_behind(0).await;
        let seeded = fixture.key(fixture.files[0].0);
        until(|| async { matches!(store.reserved_chain(seeded), Some(Chain::Latest(_))) }).await;
        older.confirm().await;
        assert_eq!(older.confirmed().await.1.granted, 1);

        newer.confirm().await;
        let (results, confirmed) = newer.confirmed().await;
        let of_file = |index| {
            results
                .iter()
                .filter(|result| result.file_id == file_of(&fixture, index))
                .collect::<Vec<_>>()
        };
        let first = of_file(0);
        assert_eq!(
            first.len(),
            2,
            "the retry's changed outcome is sent again: {first:?}"
        );
        assert_eq!(first[0].strict_outcome(), Outcome::Granted);
        assert_eq!(first[1].strict_outcome(), Outcome::ChainBehind);
        let second = of_file(1);
        assert_eq!(second.len(), 1);
        assert_eq!(outcome(second[0]), Outcome::Contention);
        assert_eq!(second[0].holder, Bytes::copy_from_slice(other.data()));
        assert_eq!(confirmed.granted, 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_that_fails_after_a_yield_cancels_the_denials_its_retry_reserved_again() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let other = fixture.another_branch("other").await;
        let legacy = Arc::new(LocalLockStore::default());
        legacy
            .lock_resources(
                "dave",
                fixture.repository,
                &[assemble_resource_for_path(&fixture.files[0].2, other)],
            )
            .await
            .expect("the legacy lock is taken");
        let store = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::slow_reserve(Duration::ZERO),
        });
        let mut parts = fixture.parts(CausalStore::Plugin(store.clone()));
        parts.legacy = Some(legacy as Arc<dyn LockStore>);
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let mut older = fixture.open_on(&service, other).await;
        fixture.entry(&older, 1).await;
        assert_eq!(outcome(&older.result().await), Outcome::Granted);

        let mut newer = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&newer, 0).await;
        assert_eq!(outcome(&newer.result().await), Outcome::Contention);
        fixture.entry(&newer, 1).await;
        until(|| async { store.completed_reservations() >= 5 }).await;
        drop(newer);
        drop(older);
        until(|| async { service.kept_for_entries().0 == 2 }).await;
        assert!(
            fixture.holder(0).await.is_none(),
            "the denial the retry reserved again is cancelled"
        );
        assert!(fixture.holder(1).await.is_none());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_transaction_that_gives_up_reports_contention_for_every_entry_and_holds_nothing() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let service = Fixture::service_with(
            fixture.parts(CausalStore::Local(fixture.store.clone())),
            AcquireLimits {
                bounds: bounds_retrying(1),
                ..AcquireLimits::default()
            },
        );
        let other = fixture.another_branch("other").await;
        let mut older = fixture.open_on(&service, other).await;
        fixture.entry(&older, 1).await;
        assert_eq!(outcome(&older.result().await), Outcome::Granted);

        let mut newer = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&newer, 0).await;
        fixture.entry(&newer, 1).await;
        newer.confirm().await;
        let (results, confirmed) = newer.confirmed().await;
        let last = |index| {
            results
                .iter()
                .rev()
                .find(|result| result.file_id == file_of(&fixture, index))
                .expect("the entry has a result")
        };
        assert_eq!(outcome(last(0)), Outcome::Contention);
        assert!(
            last(0).holder.is_empty(),
            "an entry granted before is reported afresh"
        );
        assert_eq!(outcome(last(1)), Outcome::Contention);
        assert_eq!(last(1).holder, Bytes::copy_from_slice(other.data()));
        assert_eq!(confirmed.granted, 0);
        assert!(fixture.holder(0).await.is_none());
        drop(older);
    })
    .await;
}

/// A store whose confirmed locks last a second, on a manual clock, and a service over it whose
/// transactions give up after one retry, through a store that advances that clock past a confirmed
/// lock's lease before the service's third reservation: the fixture's branch holds file 0's lock,
/// and another branch's older transaction holds file 1's reservation, so a yield's retry reserves
/// file 0 anew and the transaction then gives up. Answers the service and the older stream.
async fn expiring_under_a_give_up(fixture: &mut Fixture) -> (LoreCausalLockService, Client) {
    let clock = Clock::manual(lore_revision::util::time::timestamp());
    let lease = Lease {
        lock_ms: 1_000,
        ..Lease::default()
    };
    fixture.store = Arc::new(LocalCausalLockStore::new(
        lease,
        clock.clone(),
        CausalLockMetrics::new(&CausalLockInstrumentProvider),
    ));
    let plain = fixture.service();
    let mut holder = fixture.open_on(&plain, fixture.branch).await;
    fixture.entry(&holder, 0).await;
    assert_eq!(outcome(&holder.result().await), Outcome::Granted);
    holder.confirm().await;
    assert_eq!(holder.confirmed().await.1.granted, 1);
    let other = fixture.another_branch("other").await;
    let mut older = fixture.open_on(&plain, other).await;
    fixture.entry(&older, 1).await;
    assert_eq!(outcome(&older.result().await), Outcome::Granted);

    let reservations = AtomicUsize::new(0);
    let faulty = Arc::new(FaultyCausalStore {
        inner: fixture.store.clone(),
        fault: Fault::BeforeReserve(Box::new(move || {
            if reservations.fetch_add(1, Ordering::Relaxed) == 2 {
                clock.advance(lease.lock_ms + 1);
            }
            Box::pin(async {})
        })),
    });
    let service = Fixture::service_with(
        fixture.parts(CausalStore::Plugin(faulty)),
        AcquireLimits {
            bounds: bounds_retrying(1),
            ..AcquireLimits::default()
        },
    );
    (service, older)
}

/// A transaction that gives up after a yield's retry reserved a file it met earlier in the same
/// round as a lock the session already held reports that file as contention with no holder, not
/// as held: the lock expired between the two, and the give-up released the reservation, which
/// leaves no lock.
#[tokio::test(flavor = "multi_thread")]
async fn a_give_up_reports_a_lock_held_earlier_in_its_round_that_it_reserved_again_as_contention() {
    run(|| async {
        let mut fixture = Fixture::new(2).await;
        let (service, older) = expiring_under_a_give_up(&mut fixture).await;
        let mut responses = fixture
            .raw(
                &service,
                vec![
                    Some(Msg::Open(fixture.open_message(fixture.branch))),
                    Some(fixture.entry_message(0)),
                    Some(fixture.entry_message(1)),
                ],
            )
            .await
            .expect("the stream opens");
        let mut results = Vec::new();
        while let Some(Ok(answer)) = responses.next().await {
            if let Some(Answer::Result(result)) = answer.msg {
                results.push(result);
            }
        }
        let last = results
            .iter()
            .rev()
            .find(|result| result.file_id == file_of(&fixture, 0))
            .expect("file 0 has a result");
        assert_eq!(outcome(last), Outcome::Contention, "{results:?}");
        assert!(last.holder.is_empty() && !last.already_held, "{results:?}");
        until(|| async { fixture.holder(0).await.is_none() }).await;
        drop(older);
    })
    .await;
}

/// A service whose transactions give up after one retry, beside the original lock service holding
/// file 0's path for "dave" on another branch, whose older transaction holds file 1's reservation,
/// so that file 1 waits until the transaction gives up. Where `changed`, the store seeds file 0's
/// chain before the service's second reservation, so a yield's retry of file 0 finds its chain
/// changed and delivers it again. Answers the service, the older stream and the other branch.
async fn named_under_a_give_up(
    fixture: &Fixture,
    changed: bool,
) -> (LoreCausalLockService, Client, BranchId) {
    let legacy = Arc::new(LocalLockStore::default());
    let other = fixture.another_branch("other").await;
    legacy
        .lock_resources(
            "dave",
            fixture.repository,
            &[assemble_resource_for_path(&fixture.files[0].2, other)],
        )
        .await
        .expect("the legacy lock is taken");
    let plain = fixture.service();
    let mut older = fixture.open_on(&plain, other).await;
    fixture.entry(&older, 1).await;
    assert_eq!(outcome(&older.result().await), Outcome::Granted);
    let store = fixture.store.clone();
    let (repository, scope) = (fixture.repository, fixture.scope());
    let (file, _, _) = fixture.files[0];
    let key = fixture.key(file);
    let revision = fixture.revision;
    let reservations = Arc::new(AtomicUsize::new(0));
    let faulty = Arc::new(FaultyCausalStore {
        inner: fixture.store.clone(),
        fault: Fault::BeforeReserve(Box::new(move || {
            let seeds = changed && reservations.fetch_add(1, Ordering::Relaxed) == 1;
            let store = store.clone();
            Box::pin(async move {
                if seeds {
                    store
                        .set_if_absent(
                            repository,
                            scope,
                            &[Seed {
                                key,
                                file,
                                latest: Latest {
                                    revision,
                                    content: Hash::from_u64(0xbad),
                                    deleted: None,
                                    off_protocol: None,
                                    kept: Kept::No,
                                },
                            }],
                        )
                        .await
                        .expect("the chain latest seeds");
                }
            })
        })),
    });
    let mut parts = fixture.parts(CausalStore::Plugin(faulty));
    parts.legacy = Some(legacy as Arc<dyn LockStore>);
    let service = Fixture::service_with(
        parts,
        AcquireLimits {
            bounds: bounds_retrying(1),
            ..AcquireLimits::default()
        },
    );
    (service, older, other)
}

/// A transaction that gives up names, for an entry whose path the original lock service holds,
/// that lock's holder: for an entry an earlier round denied for it and a yield's retry delivered
/// again, and for one first reserved in the round that gives up.
#[tokio::test(flavor = "multi_thread")]
async fn a_give_up_names_the_original_lock_services_holder() {
    run(|| async {
        for earlier_round in [true, false] {
            let fixture = Fixture::new(2).await;
            let (service, older, other) = named_under_a_give_up(&fixture, earlier_round).await;
            let mut client = fixture.open_on(&service, fixture.branch).await;
            fixture.entry(&client, 0).await;
            if earlier_round {
                let denied = client.result().await;
                assert_eq!(outcome(&denied), Outcome::Contention);
                assert_eq!(denied.holder_owner, "dave");
            }
            fixture.entry(&client, 1).await;
            client.confirm().await;
            let (results, _) = client.confirmed().await;
            let last = results
                .iter()
                .rev()
                .find(|result| result.file_id == file_of(&fixture, 0))
                .expect("file 0 has a result");
            assert_eq!(outcome(last), Outcome::Contention, "{results:?}");
            assert_eq!(
                (last.holder.clone(), last.holder_owner.as_str()),
                (Bytes::copy_from_slice(other.data()), "dave"),
                "earlier round {earlier_round}: {results:?}"
            );
            drop(older);
        }
    })
    .await;
}

/// A transaction that gives up after a yield's retry reserved a file it answered, in an earlier
/// round, as a lock the session already held, replaces that answer with contention with no
/// holder: the lock expired before the retry, and the give-up released the reservation.
#[tokio::test(flavor = "multi_thread")]
async fn a_give_up_replaces_an_earlier_rounds_already_held_answer_it_reserved_again() {
    run(|| async {
        let mut fixture = Fixture::new(2).await;
        let (service, older) = expiring_under_a_give_up(&mut fixture).await;
        let mut client = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&client, 0).await;
        let held = client.result().await;
        assert!(held.already_held);
        fixture.entry(&client, 1).await;
        client.confirm().await;
        let (results, confirmed) = client.confirmed().await;
        let last = results
            .iter()
            .rev()
            .find(|result| result.file_id == file_of(&fixture, 0))
            .unwrap_or(&held);
        assert_eq!(outcome(last), Outcome::Contention, "{results:?}");
        assert!(last.holder.is_empty() && !last.already_held, "{results:?}");
        assert_eq!(confirmed.granted, 0);
        assert!(fixture.holder(0).await.is_none());
        drop(older);
    })
    .await;
}

/// A stream whose round takes its `Confirm` with its entries, whose shutdown signal is given as
/// that round reserves, and whose round then gives up waiting on another transaction, ends with
/// `UNAVAILABLE` rather than answering `Confirmed`.
#[tokio::test(flavor = "multi_thread")]
async fn a_confirm_after_a_round_that_gave_up_ends_at_a_shutdown_given_during_the_round() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let shutdown = CancellationToken::new();
        let signal = shutdown.clone();
        let faulty = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::BeforeReserve(Box::new(move || {
                signal.cancel();
                Box::pin(async {})
            })),
        });
        let service = fixture.service();
        let other = fixture.another_branch("other").await;
        let mut older = fixture.open_on(&service, other).await;
        fixture.entry(&older, 1).await;
        assert_eq!(outcome(&older.result().await), Outcome::Granted);

        let mut parts = fixture.parts(CausalStore::Plugin(faulty));
        parts.shutdown = shutdown;
        let newer = Fixture::service_with(
            parts,
            AcquireLimits {
                bounds: bounds_retrying(1),
                ..AcquireLimits::default()
            },
        );
        let mut responses = fixture
            .raw(
                &newer,
                vec![
                    Some(Msg::Open(fixture.open_message(fixture.branch))),
                    Some(fixture.entry_message(0)),
                    Some(fixture.entry_message(1)),
                    Some(Msg::Confirm(lock_v1::Confirm::default())),
                ],
            )
            .await
            .expect("the stream opens");
        let status = loop {
            match responses.next().await {
                Some(Ok(_)) => {}
                Some(Err(status)) => break status,
                None => panic!("the stream ends without failing"),
            }
        };
        assert_eq!(status.code(), Code::Unavailable);
        drop(older);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_transaction_past_its_deadline_with_no_entry_waiting_fails_with_deadline_exceeded() {
    run(|| async {
        let fixture = Fixture::new(lore_revision::lock::causal::IN_FLIGHT + 1).await;
        let store = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::slow_reserve(Duration::from_millis(200)),
        });
        let service = Fixture::service_with(
            fixture.parts(CausalStore::Plugin(store)),
            AcquireLimits {
                bounds: Bounds {
                    deadline: Duration::from_millis(100),
                    ..Bounds::default()
                },
                ..AcquireLimits::default()
            },
        );
        let mut client = fixture.open_on(&service, fixture.branch).await;
        for index in 0..fixture.files.len() {
            fixture.entry(&client, index).await;
        }
        assert_eq!(client.failure().await.code(), Code::DeadlineExceeded);
        for index in 0..fixture.files.len() {
            until(|| async { fixture.holder(index).await.is_none() }).await;
        }
    })
    .await;
}

/// A transaction whose store sheds the reservations in flight once its deadline has passed, after
/// applying them, so that it gives up with no entry waiting on another transaction, fails with the
/// throttle, `RESOURCE_EXHAUSTED`, which a client retries, rather than with `DEADLINE_EXCEEDED`,
/// and its end cancels every key the store applied.
#[tokio::test(flavor = "multi_thread")]
async fn a_transaction_shed_until_its_deadline_fails_with_the_throttle() {
    run(|| async {
        let fixture = Fixture::new(lore_revision::lock::causal::IN_FLIGHT + 1).await;
        let store = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::ReserveShedAfter {
                delay: Duration::from_millis(200),
                key: None,
            },
        });
        let service = Fixture::service_with(
            fixture.parts(CausalStore::Plugin(store)),
            AcquireLimits {
                bounds: Bounds {
                    deadline: Duration::from_millis(100),
                    ..Bounds::default()
                },
                ..AcquireLimits::default()
            },
        );
        let mut client = fixture.open_on(&service, fixture.branch).await;
        for index in 0..fixture.files.len() {
            fixture.entry(&client, index).await;
        }
        assert_eq!(client.failure().await.code(), Code::ResourceExhausted);
        for index in 0..fixture.files.len() {
            until(|| async { fixture.holder(index).await.is_none() }).await;
        }
    })
    .await;
}

/// A transaction that gives up while an entry waits on another transaction, in a round whose store
/// shed a reservation, fails with the throttle and sends none of the round's results first, the
/// denial of an entry another branch's lock holds included.
#[tokio::test(flavor = "multi_thread")]
async fn a_give_up_with_an_entry_waiting_fails_with_the_throttle_and_answers_nothing() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let plain = fixture.service();
        let locking = fixture.another_branch("locking").await;
        let mut locker = fixture.open_on(&plain, locking).await;
        fixture.entry(&locker, 0).await;
        assert_eq!(outcome(&locker.result().await), Outcome::Granted);
        locker.confirm().await;
        assert_eq!(locker.confirmed().await.1.granted, 1);
        let other = fixture.another_branch("other").await;
        let mut older = fixture.open_on(&plain, other).await;
        fixture.entry(&older, 2).await;
        assert_eq!(outcome(&older.result().await), Outcome::Granted);
        let store = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::ReserveShedAfter {
                delay: Duration::from_millis(20),
                key: Some(fixture.key(fixture.files[1].0)),
            },
        });
        let service = Fixture::service_with(
            fixture.parts(CausalStore::Plugin(store)),
            AcquireLimits {
                bounds: bounds_retrying(1),
                ..AcquireLimits::default()
            },
        );
        let mut responses = fixture
            .raw(
                &service,
                vec![
                    Some(Msg::Open(fixture.open_message(fixture.branch))),
                    Some(fixture.entry_message(0)),
                    Some(fixture.entry_message(1)),
                    Some(fixture.entry_message(2)),
                ],
            )
            .await
            .expect("the stream opens");
        let mut results = Vec::new();
        let mut failure = None;
        while let Some(answer) = responses.next().await {
            match answer {
                Ok(answer) => {
                    if let Some(Answer::Result(result)) = answer.msg {
                        results.push(result);
                    }
                }
                Err(status) => failure = Some(status.code()),
            }
        }
        assert_eq!(failure, Some(Code::ResourceExhausted), "{results:?}");
        assert!(results.is_empty(), "{results:?}");
        until(|| async { fixture.holder(1).await.is_none() }).await;
        drop(older);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn confirm_refuses_branch_moved_only_for_a_change_to_a_reserved_file() {
    run(|| async {
        let mut fixture = Fixture::new(2).await;
        let service = fixture.service();

        let mut client = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&client, 0).await;
        assert_eq!(outcome(&client.result().await), Outcome::Granted);
        fixture.change_files(1..2, 0x100).await;
        client.confirm().await;
        assert_eq!(client.confirmed().await.1.granted, 1);

        let mut client = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&client, 1).await;
        assert_eq!(outcome(&client.result().await), Outcome::Granted);
        fixture.change_files(1..2, 0x200).await;
        client.confirm().await;
        let status = client.failure().await;
        assert_eq!(status.code(), Code::FailedPrecondition);
        assert_eq!(
            error_info(&status),
            (
                ErrorReason::BranchMoved.as_str_name().to_string(),
                String::new()
            )
        );
        until(|| async { fixture.holder(1).await.is_none() }).await;

        let mut client = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&client, 0).await;
        assert!(client.result().await.already_held);
        fixture.change_files(0..1, 0x300).await;
        client.confirm().await;
        assert_eq!(
            client.confirmed().await.1.granted,
            0,
            "a lock already held isn't checked for a move of the branch"
        );
    })
    .await;
}

/// A stream whose every entry is a lock the branch already holds confirms with nothing to check for
/// a move of the branch: a branch moved to a revision the store can't read leaves the confirm
/// `Confirmed`, with no read of that revision.
#[tokio::test(flavor = "multi_thread")]
async fn a_confirm_of_only_held_locks_reads_no_latest_revision() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let service = fixture.service();
        let mut client = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&client, 0).await;
        assert_eq!(outcome(&client.result().await), Outcome::Granted);
        client.confirm().await;
        assert_eq!(client.confirmed().await.1.granted, 1);

        let mut client = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&client, 0).await;
        assert!(client.result().await.already_held);
        fixture
            .set_latest(fixture.branch, fixture.revision, Hash::from([0xee; 32]))
            .await;
        client.confirm().await;
        assert_eq!(client.confirmed().await.1.granted, 0);
    })
    .await;
}

/// Reserves the files of `fixture` at `indices` on a new stream of `service`, lets `edit` commit a
/// revision on the branch, and confirms: answers true where the confirm took the locks and false
/// where it refused with `BRANCH_MOVED`; panics otherwise.
async fn confirmed_after(
    fixture: &mut Fixture,
    service: &LoreCausalLockService,
    indices: &[usize],
    edit: impl AsyncFnOnce(&State, &Arc<RepositoryContext>),
) -> bool {
    let mut client = fixture.open_on(service, fixture.branch).await;
    for &index in indices {
        fixture.entry(&client, index).await;
        assert_eq!(outcome(&client.result().await), Outcome::Granted);
    }
    fixture.edit_branch(edit).await;
    client.confirm().await;
    match client.next().await {
        Ok(Answer::Confirmed(confirmed)) => {
            assert_eq!(confirmed.granted as usize, indices.len());
            true
        }
        Err(status) => {
            assert_eq!(status.code(), Code::FailedPrecondition);
            assert_eq!(
                error_info(&status),
                (
                    ErrorReason::BranchMoved.as_str_name().to_string(),
                    String::new()
                )
            );
            false
        }
        other => panic!("expected Confirmed or BRANCH_MOVED, not {other:?}"),
    }
}

/// A reserved file the branch moved since `Open`, its content kept, didn't change, so the confirm
/// takes its lock: a move to another directory, two files swapping their paths, and a rename of
/// the directory holding it. A rename with an edit, a move with an edit, a rename of the
/// directory holding it with an edit and a delete each change it, and the confirm refuses with
/// `BRANCH_MOVED`, as do a file deleted and replaced at its path by another file with the same
/// content, and a file the branch added twice more under its file id.
#[tokio::test(flavor = "multi_thread")]
async fn confirm_takes_a_reserved_file_the_branch_only_moved() {
    run(|| async {
        let mut fixture = Fixture::new(10).await;
        let service = fixture.service();
        let file = |index: usize| (fixture.files[index].0, fixture.files[index].1);
        let [f0, f1, f2, f3, f4, f5, f6, f7, f8, f9] = std::array::from_fn(file);
        let mut held = 0;
        fixture
            .edit_branch(async |state, writer| {
                rewrite_content(state, writer, f1, 0x100).await;
                rewrite_content(state, writer, f2, 0x200).await;
                held = add_directory(state, writer, "held").await;
                move_node(state, writer, f3.1, held, "f3.bin").await;
                move_node(state, writer, f6.1, held, "f6.bin").await;
            })
            .await;

        let moved = confirmed_after(&mut fixture, &service, &[0], async |state, writer| {
            let moved = add_directory(state, writer, "moved").await;
            move_node(state, writer, f0.1, moved, "f0.bin").await;
        })
        .await;
        assert!(moved, "a move to another directory");
        let swapped = confirmed_after(&mut fixture, &service, &[1, 2], async |state, writer| {
            move_node(state, writer, f1.1, ROOT_NODE, "swap.bin").await;
            move_node(state, writer, f2.1, ROOT_NODE, "f1.bin").await;
            move_node(state, writer, f1.1, ROOT_NODE, "f2.bin").await;
        })
        .await;
        assert!(swapped, "two files swapping their paths");
        let renamed = confirmed_after(&mut fixture, &service, &[3], async |state, writer| {
            move_node(state, writer, held, ROOT_NODE, "renamed").await;
        })
        .await;
        assert!(renamed, "a rename of the directory holding it");

        let edited = confirmed_after(&mut fixture, &service, &[4], async |state, writer| {
            move_node(state, writer, f4.1, ROOT_NODE, "f4-renamed.bin").await;
            rewrite_content(state, writer, f4, 0x400).await;
        })
        .await;
        assert!(!edited, "a rename with an edit");
        let edited = confirmed_after(&mut fixture, &service, &[5], async |state, writer| {
            let edited = add_directory(state, writer, "edited").await;
            move_node(state, writer, f5.1, edited, "f5.bin").await;
            rewrite_content(state, writer, f5, 0x500).await;
        })
        .await;
        assert!(!edited, "a move with an edit");
        let edited = confirmed_after(&mut fixture, &service, &[6], async |state, writer| {
            move_node(state, writer, held, ROOT_NODE, "renamed-again").await;
            rewrite_content(state, writer, f6, 0x600).await;
        })
        .await;
        assert!(!edited, "a rename of the directory holding it with an edit");
        let deleted = confirmed_after(&mut fixture, &service, &[7], async |state, writer| {
            state
                .node_delete(writer.clone(), f7.1)
                .await
                .expect("the file is deleted");
        })
        .await;
        assert!(!deleted, "a delete");
        let replaced = confirmed_after(&mut fixture, &service, &[8], async |state, writer| {
            state
                .node_delete(writer.clone(), f8.1)
                .await
                .expect("the file is deleted");
            in_memory::add(
                state,
                writer.clone(),
                ROOT_NODE,
                in_memory::file("f8.bin"),
                "f8.bin",
            )
            .await;
        })
        .await;
        assert!(
            !replaced,
            "a file replaced by another with the same content"
        );
        let copied = confirmed_after(&mut fixture, &service, &[9], async |state, writer| {
            for name in ["copy-a.bin", "copy-b.bin"] {
                let mut copy = in_memory::file(name);
                copy.address.context = f9.0;
                in_memory::add(state, writer.clone(), ROOT_NODE, copy, name).await;
            }
        })
        .await;
        assert!(!copied, "a file added twice more under its file id");
    })
    .await;
}

/// A branch whose only change since `Open` moves a link's pin to a revision of the linked
/// repository the store doesn't hold changes no reserved file: the confirm compares only the
/// branch's own tree, reads nothing of the linked repository, and takes the lock.
#[tokio::test(flavor = "multi_thread")]
async fn confirm_reads_nothing_below_a_link_whose_pin_moved() {
    run(|| async {
        let mut fixture = Fixture::new(1).await;
        let service = fixture.service();
        let linked = RepositoryId::from(uuid::Uuid::now_v7());
        let mut link = NodeID::default();
        fixture
            .edit_branch(async |state, writer| {
                link = add_link(
                    state,
                    writer,
                    linked,
                    BranchId::default(),
                    Hash::from_u64(0x11),
                )
                .await;
            })
            .await;

        let confirmed = confirmed_after(&mut fixture, &service, &[0], async |state, writer| {
            state
                .node_set_link_target(writer, link, LinkPin::Revision(Hash::from_u64(0x12)))
                .await
                .expect("the pin moves");
            state
                .node_mark(
                    writer,
                    link,
                    Mark::staged_and_dirty(NodeFlags::StagedModify, NodeFlags::DirtyModify),
                )
                .await
                .expect("the move is staged");
            state
                .link_update(
                    writer.clone(),
                    linked,
                    BranchId::default(),
                    Hash::from_u64(0x12),
                    link,
                )
                .await
                .expect("the link's row moves");
        })
        .await;
        assert!(confirmed);
    })
    .await;
}

/// The entries of `fixture` at `indices` sent on one stream with each one's chain latest seeded
/// behind, produced by `chain`, and the results that arrive after `EndOfEntries`, and the service.
async fn walk_entries(
    fixture: &Fixture,
    indices: std::ops::Range<usize>,
    chain: Hash,
) -> (Vec<lock_v1::EntryResult>, LoreCausalLockService) {
    for index in indices.clone() {
        fixture.seed_behind_at(index, chain).await;
    }
    let service = fixture.service();
    let mut client = fixture.open_on(&service, fixture.branch).await;
    for index in indices.clone() {
        fixture.entry(&client, index).await;
    }
    client.end_of_entries().await;
    let mut results = Vec::new();
    for _ in indices {
        results.push(client.result().await);
    }
    client.confirm().await;
    client.confirmed().await;
    (results, service)
}

/// On the paused clock, the wait for a result passes only once the stream has nothing left to
/// do, so no result by then is the held entries waiting, not a slow walk.
#[tokio::test(start_paused = true)]
async fn held_entries_walk_in_node_block_order_once_a_group_is_held_and_end_of_entries_flushes() {
    run(|| async {
        let group = lore_revision::revision::caught_up::WALK_GROUP;
        let fixture = Fixture::new(group + 6).await;
        for index in 0..fixture.files.len() {
            fixture.seed_behind(index).await;
        }
        let service = fixture.service();
        let mut client = fixture.open_on(&service, fixture.branch).await;
        for index in 0..group {
            fixture.entry(&client, index).await;
        }
        let mut walked = Vec::new();
        for _ in 0..group {
            walked.push(client.result().await);
        }
        let node_of = |file: &Bytes| {
            fixture
                .files
                .iter()
                .find(|(id, _, _)| id.data()[..] == file[..])
                .expect("a result names a file of the stream")
                .1
        };
        assert!(
            walked
                .windows(2)
                .all(|pair| node_of(&pair[0].file_id) <= node_of(&pair[1].file_id)),
            "a group walks in node order"
        );
        assert!(
            walked
                .iter()
                .all(|result| result.strict_outcome() == Outcome::ChainBehind)
        );

        for index in group..fixture.files.len() {
            fixture.entry(&client, index).await;
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(200), client.next())
                .await
                .is_err(),
            "fewer than a group stay held"
        );
        client.end_of_entries().await;
        for _ in group..fixture.files.len() {
            assert_eq!(client.result().await.strict_outcome(), Outcome::ChainBehind);
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_walk_group_never_passes_its_bound_whatever_the_rounds_hold_back() {
    run(|| async {
        let group = lore_revision::revision::caught_up::WALK_GROUP;
        let fixture = Fixture::new(2 * group).await;
        for index in 100..fixture.files.len() {
            fixture.seed_behind(index).await;
        }
        let service = fixture.service();
        let mut messages = vec![Some(Msg::Open(fixture.open_message(fixture.branch)))];
        messages.extend((0..fixture.files.len()).map(|index| Some(fixture.entry_message(index))));
        messages.push(Some(Msg::EndOfEntries(lock_v1::EndOfEntries {})));
        messages.push(Some(Msg::Confirm(lock_v1::Confirm {})));
        let mut responses = fixture
            .raw(&service, messages)
            .await
            .expect("the acquisition opens");
        let mut results = 0;
        loop {
            let answer = tokio::time::timeout(ANSWER_WAIT, responses.next())
                .await
                .expect("the stream answers in time")
                .expect("the stream answers")
                .expect("the stream doesn't fail");
            match answer.msg {
                Some(Answer::Result(_)) => results += 1,
                Some(Answer::Confirmed(confirmed)) => {
                    assert_eq!(confirmed.granted as usize, fixture.files.len());
                    break;
                }
                Some(Answer::Opened(_)) => {}
                Some(Answer::NotTaken(batch)) => panic!("every grant holds, not {batch:?}"),
                None => panic!("an answer names a message"),
            }
        }
        assert_eq!(results, fixture.files.len());
        assert!(
            service.peak_walk_group() <= group,
            "a group of {} walked, past {group}",
            service.peak_walk_group()
        );
    })
    .await;
}

/// Entries the branch lacks, held back for the walk with tombstones that carry their deletes, whose
/// paths together take more than [`WALK_PATH_BYTES`], are walked in groups whose paths take at most
/// that many bytes and one path more, each with its own path. The branch's latest revision follows
/// the deleting one and holds other files at the paths of the first and the last entry, in two
/// groups: a line that holds its path at its start ends there without the delete, so those two are
/// not in the branch, and every other entry's line reaches the deleting revision, so it is granted.
#[tokio::test(flavor = "multi_thread")]
async fn a_walk_group_holds_paths_of_at_most_its_byte_bound() {
    run(|| async {
        let directories: Vec<String> = (0..4).map(|at| format!("{at}").repeat(900)).collect();
        let path_bytes = directories.iter().map(|name| name.len() + 1).sum::<usize>() + 8;
        let count = WALK_PATH_BYTES / path_bytes + 64;
        let mut fixture = Fixture::below(count, &directories).await;
        let client_revision = fixture.revision;
        let tree = in_memory::revision_state(&fixture.context(), client_revision).await;
        let mut seeds = Vec::with_capacity(count);
        let writer = in_memory::repository_in(
            fixture.immutable.clone(),
            fixture.mutable.clone(),
            fixture.repository,
        );
        let state = State::new();
        in_memory::add(
            &state,
            writer.clone(),
            ROOT_NODE,
            in_memory::file("z.bin"),
            "z.bin",
        )
        .await;
        let deleted = in_memory::commit(&writer, &state, client_revision, fixture.branch).await;
        let reused_at = [0, count - 1];
        let state = State::new();
        in_memory::add(
            &state,
            writer.clone(),
            ROOT_NODE,
            in_memory::file("z.bin"),
            "z.bin",
        )
        .await;
        let mut parent = ROOT_NODE;
        for directory in &directories {
            parent = in_memory::add(
                &state,
                writer.clone(),
                parent,
                lore_revision::node::Node {
                    flags: NodeFlags::NoFlags.bits(),
                    mode: 0o755,
                    name_hash: lore_storage::hash::hash_string(directory),
                    ..Default::default()
                },
                directory,
            )
            .await;
        }
        for at in reused_at {
            let path = &fixture.files[at].2;
            let name = path.rsplit('/').next().expect("a path names a file");
            in_memory::add(&state, writer.clone(), parent, in_memory::file(name), name).await;
        }
        let reused = in_memory::commit(&writer, &state, deleted, fixture.branch).await;
        for &(file, node, _) in &fixture.files {
            let content = tree
                .node(fixture.context(), node)
                .await
                .expect("the node reads")
                .address
                .hash;
            seeds.push(Seed {
                key: fixture.key(file),
                file,
                latest: Latest {
                    revision: client_revision,
                    content,
                    deleted: Some(deleted),
                    off_protocol: None,
                    kept: Kept::No,
                },
            });
        }
        fixture
            .store
            .set_if_absent(fixture.repository, fixture.scope(), &seeds)
            .await
            .expect("the tombstones seed");
        fixture.revision = reused;
        let service = fixture.service();
        let open = lock_v1::Open {
            revision: Bytes::copy_from_slice(client_revision.data()),
            ..fixture.open_message(fixture.branch)
        };
        let mut messages = vec![Some(Msg::Open(open))];
        messages.extend((0..count).map(|index| Some(fixture.entry_message(index))));
        let not_in_branch = reused_at.map(|at| Bytes::copy_from_slice(fixture.files[at].0.data()));
        messages.push(Some(Msg::EndOfEntries(lock_v1::EndOfEntries {})));
        messages.push(Some(Msg::Confirm(lock_v1::Confirm {})));
        let mut responses = fixture
            .raw(&service, messages)
            .await
            .expect("the acquisition opens");
        let mut granted = 0;
        loop {
            let answer = tokio::time::timeout(ANSWER_WAIT, responses.next())
                .await
                .expect("the stream answers in time")
                .expect("the stream answers")
                .expect("the stream doesn't fail");
            match answer.msg {
                Some(Answer::Result(result)) => {
                    let expected = if not_in_branch.contains(&result.file_id) {
                        Outcome::NotInBranch
                    } else {
                        granted += 1;
                        Outcome::Granted
                    };
                    assert_eq!(outcome(&result), expected, "{:?}", result.file_id);
                }
                Some(Answer::Confirmed(confirmed)) => {
                    assert_eq!(confirmed.granted as usize, count - reused_at.len());
                    break;
                }
                Some(Answer::Opened(_)) => {}
                Some(Answer::NotTaken(batch)) => panic!("every grant holds, not {batch:?}"),
                None => panic!("an answer names a message"),
            }
        }
        assert_eq!(granted, count - reused_at.len());
        let longest = fixture.files.iter().map(|(_, _, path)| path.len()).max();
        let bound = WALK_PATH_BYTES + longest.expect("the fixture holds files");
        assert!(
            service.peak_walk_path_bytes() <= bound,
            "a group held {} bytes of paths, past {bound}",
            service.peak_walk_path_bytes()
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_s_resident_blocks_do_not_grow_with_its_acquisition() {
    run(|| async {
        let mut fixture = Fixture::new(2_000).await;
        let chain = fixture.revision_off_the_branch().await;
        for edit in 1..=3 {
            fixture.change_files(0..2_000, edit << 16).await;
        }
        let (small_results, small) = walk_entries(&fixture, 0..100, chain).await;
        let (_, large) = walk_entries(&fixture, 100..2_000, chain).await;
        assert!(
            small_results
                .iter()
                .all(|result| result.strict_outcome() == Outcome::ChainBehind)
        );
        assert!(
            small.peak_walk_blocks() > 0,
            "the walks hold the blocks they read"
        );
        assert!(
            large.peak_walk_blocks() <= small.peak_walk_blocks(),
            "{} blocks for 1,900 entries against {} for 100",
            large.peak_walk_blocks(),
            small.peak_walk_blocks()
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn advisory_allowed_counts_what_strict_chain_enforcement_would_deny() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        fixture.seed_behind(0).await;
        fixture.seed_behind(2).await;
        let recorder = Recorder::new();
        let service = LoreCausalLockService::with_instruments(
            fixture.parts(CausalStore::Local(fixture.store.clone())),
            NonZeroUsize::new(4).unwrap(),
            AcquireLimits::default(),
            &recorder,
        );
        let mut client = fixture.open_on(&service, fixture.branch).await;
        for index in 0..3 {
            fixture.entry(&client, index).await;
        }
        client.confirm().await;
        let (results, confirmed) = client.confirmed().await;
        assert_eq!(confirmed.granted, 3);
        let behind: Vec<_> = results
            .iter()
            .filter(|result| result.strict_outcome() == Outcome::ChainBehind)
            .collect();
        assert_eq!(behind.len(), 2);
        assert!(
            behind
                .iter()
                .all(|result| outcome(result) == Outcome::Granted
                    && result.latest == Bytes::copy_from_slice(fixture.revision.data())
                    && result.scope_id == Bytes::copy_from_slice(fixture.scope().data()))
        );
        let caught_up = results
            .iter()
            .find(|result| result.file_id == file_of(&fixture, 1))
            .expect("file 1 has a result");
        assert_eq!(caught_up.strict_outcome(), Outcome::Granted);
        assert!(
            caught_up.scope_id.is_empty(),
            "only a strict denial names the scope"
        );
        until(|| async {
            recorder.counter_by("test.advisory.allowed", "outcome")
                == vec![("chain_behind".to_string(), 2)]
        })
        .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_confirm_sends_one_resource_locked_for_the_branch_and_user_with_every_lock() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let (notification, sent) = recording_notifications();
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.notification = Arc::new(notification);
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let mut client = fixture.open_on(&service, fixture.branch).await;
        for index in 0..3 {
            fixture.entry(&client, index).await;
        }
        client.confirm().await;
        client.confirmed().await;
        assert!(client.ends().await);
        until(|| async { !sent.lock().unwrap().is_empty() }).await;
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        let (branch, user, resources) = &sent[0];
        assert_eq!(*branch, fixture.branch);
        assert_eq!(user, "<unknown>");
        let mut paths: Vec<_> = resources
            .iter()
            .map(|resource| resource.description.clone())
            .collect();
        paths.sort();
        let mut expected: Vec<_> = fixture
            .files
            .iter()
            .map(|(_, _, path)| path.clone())
            .collect();
        expected.sort();
        assert_eq!(paths, expected);
        assert!(resources.iter().all(|resource| {
            *resource == assemble_resource_for_path(&resource.description, fixture.branch)
        }));
    })
    .await;
}

/// A confirm of fewer locks than one notification names, whose paths together pass the bytes one
/// notification carries, sends them in several notifications, each within those bytes, every lock
/// once.
#[tokio::test(flavor = "multi_thread")]
async fn locks_whose_paths_pass_one_notification_s_bytes_are_announced_in_several() {
    run(|| async {
        let directories: Vec<String> = (0..4)
            .map(|level| format!("{level}{}", "d".repeat(899)))
            .collect();
        let count = 400;
        let fixture = Fixture::below(count, &directories).await;
        let (notification, sent) = recording_notifications();
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.notification = Arc::new(notification);
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let mut client = fixture.open_on(&service, fixture.branch).await;
        for index in 0..count {
            fixture.entry(&client, index).await;
            client.result().await;
        }
        client.confirm().await;
        client.confirmed().await;
        assert!(client.ends().await);
        until(|| async {
            sent.lock()
                .unwrap()
                .iter()
                .map(|(_, _, resources)| resources.len())
                .sum::<usize>()
                == count
        })
        .await;
        let sent = sent.lock().unwrap();
        assert!(sent.len() > 1, "{} notifications", sent.len());
        for (_, _, resources) in sent.iter() {
            let bytes: usize = resources
                .iter()
                .map(|resource| resource.description.len())
                .sum();
            assert!(
                bytes <= NOTIFIED_BYTES,
                "{bytes} bytes of paths in one notification"
            );
        }
    })
    .await;
}

/// The built-in notification sender, serving its subscriptions over TCP, and a subscriber of the
/// repository of [`SUBSCRIBED`] through a client that decodes at most the default 4 MiB of one
/// message, with the server's task.
async fn subscribed() -> (
    Arc<lore_server::notification::local::NotificationSender>,
    tonic::Streaming<lore_proto::lore::notification::Event>,
    tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
) {
    use lore_proto::lore::notification::SubscribeRequest;
    use lore_proto::lore::notification::notification_service_client::NotificationServiceClient;
    use lore_proto::lore::notification::notification_service_server::NotificationServiceServer;
    use lore_server::authnz::repository_authorizer::AllowAllRepositoryAuthorizer;
    use lore_server::grpc::notification_service::NotificationService;

    let sender = Arc::new(lore_server::notification::local::NotificationSender::default());
    let service = NotificationService::new(
        sender.clone(),
        Arc::new(AllowAllRepositoryAuthorizer),
        Duration::from_secs(5),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = lore_base::lore_spawn!(
        tonic::transport::Server::builder()
            .add_service(NotificationServiceServer::new(service))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
    );
    let mut client = NotificationServiceClient::connect(format!("http://{address}"))
        .await
        .unwrap();
    let events = client
        .subscribe(SubscribeRequest {
            repository: Context::from(SUBSCRIBED).into(),
        })
        .await
        .unwrap()
        .into_inner();
    (sender, events, server)
}

/// The repository [`subscribed`] subscribes to.
const SUBSCRIBED: [u8; 16] = [7; 16];

/// The resources of the next `resource_locked` event `events` delivers, for `owner`, which the
/// subscriber decodes within its limit.
async fn next_locked(
    events: &mut tonic::Streaming<lore_proto::lore::notification::Event>,
    owner: &str,
) -> Vec<lore_proto::lock::Resource> {
    use lore_proto::lore::notification::event::Event;

    let event = tokio::time::timeout(Duration::from_secs(10), events.message())
        .await
        .expect("an event arrives")
        .expect("the subscriber decodes the event")
        .expect("the stream stays open");
    let Some(Event::ResourceLocked(locked)) = event.event else {
        panic!("not a resource_locked event: {event:?}");
    };
    assert_eq!(locked.user_id, owner);
    locked.resources
}

/// A lock whose resource alone encodes past the bytes one notification names is announced with
/// its path cut at a character boundary to fit and the hash of its full path, so a subscriber that
/// decodes at most the default 4 MiB of one message receives it, for the longest owner `Open`
/// accepts, and the event that follows it on the same stream.
#[tokio::test(flavor = "multi_thread")]
async fn an_oversized_lock_is_announced_cut_and_its_subscriber_receives_the_next_event() {
    use lore_revision::notification::NotificationSender as _;

    let (sender, mut events, server) = subscribed().await;
    let repository: RepositoryId = Context::from(SUBSCRIBED).into();
    let branch: BranchId = Context::from([8u8; 16]);
    let owner = "o".repeat(MAX_OWNER_BYTES);
    let path = format!("a{}/file", "é".repeat(5 << 19));
    let oversized = assemble_resource_for_path(&path, branch);
    let mut part = NotificationPart::default();
    let mut resource = oversized.clone();
    assert!(!part.ready(&mut resource));
    assert!(resource.description.capacity() <= NOTIFIED_BYTES);
    part.push(resource);
    sender
        .resource_locked(repository, branch, &owner, part.resources())
        .await;
    let ordinary = assemble_resource_for_path("ordinary", branch);
    sender
        .resource_locked(repository, branch, &owner, std::slice::from_ref(&ordinary))
        .await;

    let [cut] = <[_; 1]>::try_from(next_locked(&mut events, &owner).await).unwrap();
    assert_eq!(cut.hash, Bytes::from(oversized.hash));
    assert!(cut.description.len() <= NOTIFIED_BYTES);
    assert!(path.starts_with(&cut.description));
    let [next] = <[_; 1]>::try_from(next_locked(&mut events, &owner).await).unwrap();
    assert_eq!(next.description, ordinary.description);
    server.abort();
}

/// A notification of many locks, whose paths together pass the bytes one notification names
/// several times over and whose count passes the locks one names, built a resource at a time,
/// never holds more than one notification's bytes and locks, cuts the one path too long for a
/// notification alone, and is announced in parts a subscriber decodes within its default 4 MiB,
/// every lock once and in order.
#[tokio::test(flavor = "multi_thread")]
async fn a_notification_built_a_lock_at_a_time_holds_at_most_one_part() {
    use lore_revision::notification::NotificationSender as _;

    let (sender, mut events, server) = subscribed().await;
    let repository: RepositoryId = Context::from(SUBSCRIBED).into();
    let branch: BranchId = Context::from([8u8; 16]);
    let owner = "o".repeat(MAX_OWNER_BYTES);
    let mut paths: Vec<String> = (0..1_500)
        .map(|index| format!("{index:04}/{}", "p".repeat(2_000)))
        .collect();
    paths.extend((0..2_000).map(|index| format!("short/{index}")));
    paths.insert(700, format!("long/{}", "q".repeat(3 << 20)));
    let mut part = NotificationPart::default();
    let mut sent = 0;
    for path in &paths {
        let mut resource = assemble_resource_for_path(path, branch);
        if part.ready(&mut resource) {
            sender
                .resource_locked(repository, branch, &owner, part.resources())
                .await;
            sent += 1;
            part.clear();
        }
        part.push(resource);
        assert!(
            part.bytes() <= NOTIFIED_BYTES,
            "{} bytes held",
            part.bytes()
        );
        assert!(
            part.resources()
                .iter()
                .all(|resource| resource.description.capacity() <= NOTIFIED_BYTES)
        );
        assert!(part.resources().len() <= NOTIFIED_LOCKS);
    }
    sender
        .resource_locked(repository, branch, &owner, part.resources())
        .await;
    sent += 1;

    let mut announced = Vec::with_capacity(paths.len());
    for _ in 0..sent {
        announced.extend(next_locked(&mut events, &owner).await);
    }
    assert_eq!(announced.len(), paths.len());
    for (resource, path) in announced.iter().zip(&paths) {
        assert_eq!(
            resource.hash,
            Bytes::from(assemble_resource_for_path(path, branch).hash)
        );
        assert!(path.starts_with(&resource.description));
    }
    server.abort();
}

/// A confirm the store fails after it confirmed some of the keys fails the stream, and the locks
/// it took stay held and are announced in `resource_locked`; the other reservations are cancelled.
#[tokio::test(flavor = "multi_thread")]
async fn a_confirm_that_fails_part_way_announces_the_locks_it_took() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let (notification, sent) = recording_notifications();
        let store = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::ConfirmFailsAfterOne,
        });
        let mut parts = fixture.parts(CausalStore::Plugin(store));
        parts.notification = Arc::new(notification);
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let mut client = fixture.open_on(&service, fixture.branch).await;
        for index in 0..3 {
            fixture.entry(&client, index).await;
            assert_eq!(outcome(&client.result().await), Outcome::Granted);
        }
        client.confirm().await;
        assert_eq!(client.failure().await.code(), Code::Unavailable);
        until(|| async { !sent.lock().unwrap().is_empty() }).await;
        let sent = std::mem::take(&mut *sent.lock().unwrap());
        assert_eq!(sent.len(), 1);
        let (branch, _, resources) = &sent[0];
        assert_eq!(*branch, fixture.branch);
        assert_eq!(
            *resources,
            [assemble_resource_for_path(
                &fixture.files[0].2,
                fixture.branch
            )]
        );
        assert!(
            fixture
                .holder(0)
                .await
                .is_some_and(|holder| holder.confirmed)
        );
        for index in 1..3 {
            assert!(fixture.holder(index).await.is_none(), "{index}");
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn lapsed_reservations_past_one_batch_are_named_in_order_across_batches_before_confirmed() {
    run(|| async {
        let batch = 1_024;
        let lapsing = batch + 1;
        let mut fixture = Fixture::new(lapsing + 1).await;
        let clock = Clock::manual(lore_revision::util::time::timestamp());
        fixture.store = Arc::new(LocalCausalLockStore::new(
            Lease::default(),
            clock.clone(),
            CausalLockMetrics::new(&CausalLockInstrumentProvider),
        ));
        let service = Fixture::service_with(
            fixture.parts(CausalStore::Local(fixture.store.clone())),
            AcquireLimits::default(),
        );
        let mut client = fixture.open_on(&service, fixture.branch).await;
        for index in 0..lapsing {
            fixture.entry(&client, index).await;
        }
        for _ in 0..lapsing {
            assert_eq!(outcome(&client.result().await), Outcome::Granted);
        }
        clock.advance(Lease::default().reservation_ms + 1);
        fixture.entry(&client, lapsing).await;
        assert_eq!(outcome(&client.result().await), Outcome::Granted);
        client.confirm().await;
        let (_, confirmed) = client.confirmed().await;

        assert_eq!(confirmed.granted, 1);
        assert_eq!(confirmed.not_confirmed_count as usize, lapsing);
        assert_eq!(confirmed.not_moved_count, 0);
        let sizes: Vec<usize> = client
            .not_taken
            .iter()
            .map(|taken| taken.not_confirmed.len())
            .collect();
        assert_eq!(
            sizes,
            [batch, 1],
            "the lapsed ids arrive one batch at a time"
        );
        let named: Vec<Bytes> = client
            .not_taken
            .iter()
            .flat_map(|taken| taken.not_confirmed.iter().cloned())
            .collect();
        let expected: Vec<Bytes> = (0..lapsing).map(|index| file_of(&fixture, index)).collect();
        assert_eq!(named, expected, "in the order the entries were sent");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reservation_that_lapses_before_the_confirm_is_named_and_takes_no_lock() {
    run(|| async {
        let mut fixture = Fixture::new(2).await;
        let clock = Clock::manual(lore_revision::util::time::timestamp());
        fixture.store = Arc::new(LocalCausalLockStore::new(
            Lease::default(),
            clock.clone(),
            CausalLockMetrics::new(&CausalLockInstrumentProvider),
        ));
        let (notification, sent) = recording_notifications();
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.notification = Arc::new(notification);
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let mut client = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&client, 0).await;
        assert_eq!(outcome(&client.result().await), Outcome::Granted);
        clock.advance(Lease::default().reservation_ms + 1);
        fixture.entry(&client, 1).await;
        assert_eq!(outcome(&client.result().await), Outcome::Granted);
        client.confirm().await;
        let (_, confirmed) = client.confirmed().await;
        assert_eq!(confirmed.granted, 1);
        assert_eq!(confirmed.not_confirmed_count, 1);
        assert_eq!(client.not_taken.len(), 1);
        assert_eq!(client.not_taken[0].not_confirmed, [file_of(&fixture, 0)]);
        assert!(fixture.holder(0).await.is_none());
        assert!(
            fixture
                .holder(1)
                .await
                .is_some_and(|holder| holder.confirmed)
        );
        assert!(client.ends().await);
        until(|| async { !sent.lock().unwrap().is_empty() }).await;
        let sent = sent.lock().unwrap();
        let paths: Vec<_> = sent[0]
            .2
            .iter()
            .map(|resource| resource.description.as_str())
            .collect();
        assert_eq!(
            paths,
            [fixture.files[1].2.as_str()],
            "only the lock the confirm took is notified"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_locks_of_a_large_confirm_are_notified_a_thousand_and_twenty_four_at_a_time() {
    run(|| async {
        let fixture = Fixture::new(2 * 1_024 + 1).await;
        let (notification, sent) = recording_notifications();
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.notification = Arc::new(notification);
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let mut client = fixture.open_on(&service, fixture.branch).await;
        for index in 0..fixture.files.len() {
            fixture.entry(&client, index).await;
        }
        client.confirm().await;
        client.confirmed().await;
        assert!(client.ends().await);
        until(|| async { sent.lock().unwrap().len() == 3 }).await;
        let sent = sent.lock().unwrap();
        assert!(
            sent.iter()
                .all(|(_, _, resources)| resources.len() <= 1_024)
        );
        let mut paths: Vec<_> = sent
            .iter()
            .flat_map(|(_, _, resources)| resources.iter().map(|resource| &resource.description))
            .collect();
        paths.sort();
        let mut expected: Vec<_> = fixture.files.iter().map(|(_, _, path)| path).collect();
        expected.sort();
        assert_eq!(paths, expected, "every lock is notified once");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_without_confirm_cancels_every_reservation() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let service = fixture.service();
        let mut client = fixture.open_on(&service, fixture.branch).await;
        for index in 0..3 {
            fixture.entry(&client, index).await;
        }
        for _ in 0..3 {
            assert_eq!(outcome(&client.result().await), Outcome::Granted);
        }
        assert!(fixture.holder(0).await.is_some());
        let Client {
            requests,
            mut responses,
            ..
        } = client;
        drop(requests);
        assert!(responses.next().await.is_none());
        for index in 0..3 {
            until(|| async { fixture.holder(index).await.is_none() }).await;
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_idle_timeout_counts_from_the_last_message_either_side() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let idle = Duration::from_millis(300);
        let store = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::slow_reserve(Duration::from_millis(250)),
        });
        let service = Fixture::service_with(
            fixture.parts(CausalStore::Plugin(store)),
            AcquireLimits {
                idle_timeout: idle,
                ..AcquireLimits::default()
            },
        );

        let mut client = fixture.open_on(&service, fixture.branch).await;
        for index in 0..2 {
            fixture.entry(&client, index).await;
            assert_eq!(outcome(&client.result().await), Outcome::Granted);
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        fixture.entry(&client, 2).await;
        client.confirm().await;
        assert_eq!(client.confirmed().await.1.granted, 3);

        let mut idle_client = fixture.open_on(&service, fixture.branch).await;
        let status = idle_client.failure().await;
        assert_eq!(status.code(), Code::DeadlineExceeded);
    })
    .await;
}

/// A stream open and idle when the server's shutdown signal fires ends at once with
/// `UNAVAILABLE`, rather than at its idle timeout, and cancels its reservation.
#[tokio::test(start_paused = true)]
async fn an_idle_stream_ends_at_the_server_s_shutdown_and_cancels_its_reservation() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let shutdown = CancellationToken::new();
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.shutdown = shutdown.clone();
        let service = Fixture::service_with(parts, AcquireLimits::default());

        let mut client = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&client, 0).await;
        assert_eq!(outcome(&client.result().await), Outcome::Granted);
        assert!(fixture.holder(0).await.is_some());

        shutdown.cancel();
        let ended = client.failure().await;
        assert_eq!(ended.code(), Code::Unavailable);
        assert!(ended.get_error_details().error_info().is_none());
        until(|| async { fixture.holder(0).await.is_none() }).await;
    })
    .await;
}

/// A stream whose `Confirm` the round of its entries took with them, and whose shutdown signal is
/// given while that round reserves, ends with `UNAVAILABLE` rather than confirming, and cancels
/// its reservation.
#[tokio::test(flavor = "multi_thread")]
async fn a_confirm_taken_with_its_round_ends_at_a_shutdown_given_during_the_round() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let shutdown = CancellationToken::new();
        let signal = shutdown.clone();
        let faulty = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::BeforeReserve(Box::new(move || {
                signal.cancel();
                Box::pin(async {})
            })),
        });
        let mut parts = fixture.parts(CausalStore::Plugin(faulty));
        parts.shutdown = shutdown;
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let mut responses = fixture
            .raw(
                &service,
                vec![
                    Some(Msg::Open(fixture.open_message(fixture.branch))),
                    Some(fixture.entry_message(0)),
                    Some(Msg::Confirm(lock_v1::Confirm::default())),
                ],
            )
            .await
            .expect("the stream opens");
        let status = loop {
            match responses.next().await {
                Some(Ok(_)) => {}
                Some(Err(status)) => break status,
                None => panic!("the stream ends without failing"),
            }
        };
        assert_eq!(status.code(), Code::Unavailable);
        until(|| async { fixture.holder(0).await.is_none() }).await;
    })
    .await;
}

/// A stream whose shutdown signal is given while its `Confirm` reads the branch's latest revision
/// ends with `UNAVAILABLE` rather than confirming, and cancels its reservation.
#[tokio::test(flavor = "multi_thread")]
async fn a_confirm_ends_at_a_shutdown_given_while_it_reads_the_branch_s_latest_revision() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let (latest_key, _key_type) = branch::mutable_key(
            lore_revision::repository::SALT_LORE,
            branch::LATEST,
            fixture.repository,
            fixture.branch,
        );
        let gated = crate::store::test_support::GatedLoadStore::passing_first(
            fixture.mutable.clone(),
            [latest_key],
            1,
        );
        let shutdown = CancellationToken::new();
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.mutable_store = gated.clone();
        parts.shutdown = shutdown.clone();
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let mut responses = fixture
            .raw(
                &service,
                vec![
                    Some(Msg::Open(fixture.open_message(fixture.branch))),
                    Some(fixture.entry_message(0)),
                    Some(Msg::Confirm(lock_v1::Confirm::default())),
                ],
            )
            .await
            .expect("the stream opens");
        gated.wait_for_in_flight(|in_flight| *in_flight == 1).await;
        shutdown.cancel();
        gated.open();
        let status = loop {
            match responses.next().await {
                Some(Ok(_)) => {}
                Some(Err(status)) => break status,
                None => panic!("the stream ends without failing"),
            }
        };
        assert_eq!(status.code(), Code::Unavailable);
        until(|| async { fixture.holder(0).await.is_none() }).await;
    })
    .await;
}

/// A stream whose client takes no result fills its response channel, and ends at the server's
/// shutdown with `UNAVAILABLE`, which the client reads after the results queued before it: the
/// place the stream kept for its status needs no room, so the stream ends, its reservations
/// cancelled, before the client reads anything.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_whose_client_takes_no_result_ends_at_shutdown_with_its_status() {
    run(|| async {
        let fixture = Fixture::new(200).await;
        let shutdown = CancellationToken::new();
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.shutdown = shutdown.clone();
        let service = Fixture::service_with(parts, AcquireLimits::default());

        let mut client = fixture.open_on(&service, fixture.branch).await;
        for index in 0..fixture.files.len() {
            fixture.entry(&client, index).await;
        }
        until(|| async {
            let mut held = 0;
            for index in 0..fixture.files.len() {
                held += usize::from(fixture.holder(index).await.is_some());
            }
            held >= 64
        })
        .await;

        shutdown.cancel();
        until(|| async { service.kept_for_entries().0 > 0 }).await;
        for index in 0..fixture.files.len() {
            assert!(
                fixture.holder(index).await.is_none(),
                "file {index} is held"
            );
        }
        assert_eq!(client.failure().await.code(), Code::Unavailable);
    })
    .await;
}

/// A stream that confirmed and can't send `Confirmed`, its response channel full of the results its
/// client hasn't taken, ends at the server's shutdown with `UNAVAILABLE` in the place it kept for
/// its status, which the client reads after the results: its locks stay held.
#[tokio::test(flavor = "multi_thread")]
async fn a_confirmed_stream_that_cant_send_confirmed_at_shutdown_ends_with_unavailable() {
    run(|| async {
        let fixture = Fixture::new(lore_server::grpc::causal_lock::acquire::RESPONSES - 1).await;
        let shutdown = CancellationToken::new();
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.shutdown = shutdown.clone();
        let service = Fixture::service_with(parts, AcquireLimits::default());

        let mut client = fixture.open_on(&service, fixture.branch).await;
        for index in 0..fixture.files.len() {
            fixture.entry(&client, index).await;
        }
        client.confirm().await;
        for index in 0..fixture.files.len() {
            until(|| async {
                fixture
                    .holder(index)
                    .await
                    .is_some_and(|holder| holder.confirmed)
            })
            .await;
        }

        shutdown.cancel();
        until(|| async { service.kept_for_entries().0 > 0 }).await;
        assert_eq!(client.failure().await.code(), Code::Unavailable);
        for index in 0..fixture.files.len() {
            assert!(
                fixture
                    .holder(index)
                    .await
                    .is_some_and(|holder| holder.confirmed),
                "file {index} is held"
            );
        }
    })
    .await;
}

/// A stream that hasn't sent `Open` when the server's shutdown signal is given ends with
/// `UNAVAILABLE` rather than at its idle timeout.
#[tokio::test(start_paused = true)]
async fn a_stream_without_open_ends_at_the_server_s_shutdown() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let shutdown = CancellationToken::new();
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.shutdown = shutdown.clone();
        let service = Fixture::service_with(parts, AcquireLimits::default());

        shutdown.cancel();
        let mut request = Request::new(futures::stream::pending::<
            Result<lock_v1::AcquireRequest, Status>,
        >());
        request.metadata_mut().insert_bin(
            REPOSITORY_ID_KEY,
            tonic::metadata::BinaryMetadataValue::from_bytes(fixture.repository.data()),
        );
        let refused = service
            .acquire_from(request)
            .await
            .err()
            .expect("the stream fails");
        assert_eq!(refused.code(), Code::Unavailable);
    })
    .await;
}

/// A stream whose next message arrives after the server's shutdown signal ends with
/// `UNAVAILABLE` before it takes that message: the entry gets no result.
#[tokio::test]
async fn a_message_after_the_server_s_shutdown_ends_the_stream_untaken() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let shutdown = CancellationToken::new();
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.shutdown = shutdown.clone();
        let service = Fixture::service_with(parts, AcquireLimits::default());

        let mut client = fixture.open_on(&service, fixture.branch).await;
        shutdown.cancel();
        fixture.entry(&client, 0).await;
        let status = client.next().await.expect_err("the stream fails");
        assert_eq!(status.code(), Code::Unavailable);
        assert!(fixture.holder(0).await.is_none());
    })
    .await;
}

/// The gRPC server's own shutdown signal ends an `Acquire` stream it serves: the stream that sent
/// `Open` and waits for its client's next message ends with `UNAVAILABLE`, and the server stops.
#[tokio::test(flavor = "multi_thread")]
async fn the_server_s_shutdown_signal_ends_an_acquire_stream_it_serves() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let server = crate::grpc::server::public_server(
            fixture.immutable.clone(),
            fixture.mutable.clone(),
            lore_server::lock::LockStores {
                legacy: None,
                causal: Some(CausalStore::Local(fixture.store.clone())),
            },
        );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("binds a port");
        listener
            .set_nonblocking(true)
            .expect("sets the socket nonblocking");
        let address = listener.local_addr().expect("the bound address");
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let served = lore_base::lore_spawn!(server.serve_with_listener(listener, async move {
            let _ = stopped.await;
        }));

        let mut client = lock_v1::causal_lock_service_client::CausalLockServiceClient::connect(
            format!("http://{address}"),
        )
        .await
        .expect("connects");
        let (requests, received) = mpsc::channel(1);
        requests
            .send(lock_v1::AcquireRequest {
                msg: Some(Msg::Open(fixture.open_message(fixture.branch))),
            })
            .await
            .expect("Open is queued");
        let mut request = Request::new(ReceiverStream::new(received));
        request.metadata_mut().insert_bin(
            REPOSITORY_ID_KEY,
            tonic::metadata::BinaryMetadataValue::from_bytes(fixture.repository.data()),
        );
        let mut responses = client
            .acquire(request)
            .await
            .expect("the server read Open")
            .into_inner();
        let opened = responses.next().await.expect("an answer").expect("Opened");
        assert!(matches!(opened.msg, Some(Answer::Opened(_))));

        stop.send(()).expect("the server waits for its signal");
        let status = tokio::time::timeout(ANSWER_WAIT, responses.next())
            .await
            .expect("the stream ends before the idle timeout")
            .expect("the stream answers")
            .expect_err("the stream fails");
        assert_eq!(status.code(), Code::Unavailable);
        drop(requests);
        tokio::time::timeout(ANSWER_WAIT, served)
            .await
            .expect("the server stops before the idle timeout")
            .expect("the server joins")
            .expect("the server stops cleanly");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_reservations_of_a_large_stream_overlap_in_the_window() {
    run(|| async {
        let fixture = Fixture::new(5_000).await;
        let store = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::slow_reserve(Duration::from_millis(2)),
        });
        let service = Fixture::service_with(
            fixture.parts(CausalStore::Plugin(store.clone())),
            AcquireLimits::default(),
        );
        let mut client = fixture.open_on(&service, fixture.branch).await;
        for index in 0..fixture.files.len() {
            fixture.entry(&client, index).await;
        }
        client.confirm().await;
        let (_, confirmed) = client.confirmed().await;
        assert_eq!(confirmed.granted as usize, fixture.files.len());
        let peak = store.peak_reservations();
        assert!(
            peak > 1 && peak <= lore_revision::lock::causal::IN_FLIGHT,
            "{peak} reservations in flight at most"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_entry_neither_revision_holds_is_not_in_the_branch_and_reserves_nothing() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let service = fixture.service();
        let mut client = fixture.open_on(&service, fixture.branch).await;
        let (file, _, _) = fixture.files[0];
        let other_node = fixture.files[1].1;
        client
            .send(Msg::Entry(lock_v1::Entry {
                file_id: Bytes::copy_from_slice(file.data()),
                node_id: other_node,
            }))
            .await;
        assert_eq!(outcome(&client.result().await), Outcome::NotInBranch);
        assert!(fixture.holder(0).await.is_none());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_entry_for_a_mergeable_file_is_not_unmergeable_and_reserves_nothing() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        fixture.store_metadata("psd").await;
        let service = fixture.service();
        let mut client = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&client, 0).await;
        client.confirm().await;
        let (results, confirmed) = client.confirmed().await;
        assert_eq!(outcome(&results[0]), Outcome::NotUnmergeable);
        assert_eq!(confirmed.granted, 0);
        assert!(fixture.holder(0).await.is_none());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_entry_whose_node_moved_resolves_through_its_path_in_the_client_s_revision() {
    run(|| async {
        let mut fixture = Fixture::new(1).await;
        let client_revision = fixture.revision;
        let (file, node, path) = fixture.files[0].clone();
        let writer = in_memory::repository_in(
            fixture.immutable.clone(),
            fixture.mutable.clone(),
            fixture.repository,
        );
        let state = State::new();
        let first = in_memory::add(
            &state,
            writer.clone(),
            ROOT_NODE,
            in_memory::file("z.bin"),
            "z.bin",
        )
        .await;
        assert_eq!(
            first, node,
            "the client's node holds another file at the latest"
        );
        let mut moved = in_memory::file(&path);
        moved.address.context = file;
        let renumbered = in_memory::add(&state, writer.clone(), ROOT_NODE, moved, &path).await;
        let latest = in_memory::commit(&writer, &state, client_revision, fixture.branch).await;
        fixture.revision = latest;

        let service = fixture.service();
        let open = lock_v1::Open {
            revision: Bytes::copy_from_slice(client_revision.data()),
            ..fixture.open_message(fixture.branch)
        };
        let mut client = fixture
            .open(&service, open, |request| request)
            .await
            .expect("the acquisition opens");
        fixture.entry(&client, 0).await;
        client.confirm().await;
        let (results, confirmed) = client.confirmed().await;
        assert_eq!(outcome(&results[0]), Outcome::Granted);
        assert_eq!(confirmed.granted, 1);
        let holder = fixture.holder(0).await.expect("the file is locked");
        assert_eq!(holder.node_id, renumbered);
        assert_eq!(holder.resolved_revision, latest);
    })
    .await;
}

/// Asserts that `status` refuses a message out of order: `INVALID_ARGUMENT`, with no reason.
fn assert_out_of_order(status: &Status) {
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert!(status.get_error_details().error_info().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_out_of_order_fails_the_stream_with_invalid_argument() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let service = fixture.service();
        let open = || Some(Msg::Open(fixture.open_message(fixture.branch)));
        let entry = |index| Some(fixture.entry_message(index));
        let end = || Some(Msg::EndOfEntries(lock_v1::EndOfEntries {}));
        let confirm = || Some(Msg::Confirm(lock_v1::Confirm {}));

        for before_open in [vec![entry(0)], vec![end()], vec![confirm()], vec![None]] {
            let refused = fixture
                .raw(&service, before_open)
                .await
                .err()
                .expect("the stream is refused before it opens");
            assert_out_of_order(&refused);
        }
        for after_open in [
            vec![open(), open()],
            vec![open(), entry(0), end(), end()],
            vec![open(), entry(0), confirm(), entry(1)],
            vec![open(), confirm(), end()],
            vec![open(), None],
        ] {
            let mut responses = fixture
                .raw(&service, after_open)
                .await
                .expect("the stream opens");
            let status = loop {
                match responses.next().await.expect("the stream fails") {
                    Ok(answer) => assert!(
                        !matches!(answer.msg, Some(Answer::Confirmed(_))),
                        "the stream confirms nothing"
                    ),
                    Err(status) => break status,
                }
            };
            assert_out_of_order(&status);
        }
        for index in 0..2 {
            until(|| async { fixture.holder(index).await.is_none() }).await;
        }
    })
    .await;
}

/// An `Open` whose owner is longer than [`MAX_OWNER_BYTES`] is refused with `INVALID_ARGUMENT`
/// naming the field, before the roles an owner other than the caller takes are asked for, and an
/// owner of that many bytes opens.
#[tokio::test(flavor = "multi_thread")]
async fn an_owner_past_its_bound_is_refused_at_open() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.authorizer = Tier::Resource.authorizer();
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let repository = fixture.repository;
        let naming = |len: usize| lock_v1::Open {
            owner: "o".repeat(len),
            ..fixture.open_message(fixture.branch)
        };
        let status = fixture
            .open(&service, naming(MAX_OWNER_BYTES + 1), move |request| {
                as_user(request, repository, "alice", &["read", "write"])
            })
            .await
            .err()
            .expect("Open is refused");
        assert_eq!(status.code(), Code::InvalidArgument);
        assert_eq!(
            error_info(&status),
            (
                ErrorReason::InvalidFormat.as_str_name().to_string(),
                "owner".to_string()
            )
        );
        assert!(
            fixture
                .open(&service, naming(MAX_OWNER_BYTES), move |request| {
                    as_user(request, repository, "alice", &["read", "write", "owner"])
                })
                .await
                .is_ok(),
            "an owner of {MAX_OWNER_BYTES} bytes opens"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_id_or_an_unknown_branch_is_refused() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let service = fixture.service();
        let refused_open = |open: lock_v1::Open| {
            let service = &service;
            let fixture = &fixture;
            async move {
                fixture
                    .raw(service, vec![Some(Msg::Open(open))])
                    .await
                    .err()
                    .expect("Open is refused")
            }
        };
        let invalid_format = ErrorReason::InvalidFormat.as_str_name().to_string();
        for (open, reason, field) in [
            (
                lock_v1::Open {
                    branch: Bytes::from_static(&[1; 15]),
                    ..fixture.open_message(fixture.branch)
                },
                invalid_format.clone(),
                "branch",
            ),
            (
                lock_v1::Open {
                    branch: Bytes::new(),
                    ..fixture.open_message(fixture.branch)
                },
                ErrorReason::MissingRequiredField.as_str_name().to_string(),
                "branch",
            ),
            (
                lock_v1::Open {
                    revision: Bytes::from_static(&[1; 5]),
                    ..fixture.open_message(fixture.branch)
                },
                invalid_format.clone(),
                "revision",
            ),
        ] {
            let status = refused_open(open).await;
            assert_eq!(status.code(), Code::InvalidArgument);
            assert_eq!(error_info(&status), (reason, field.to_string()));
        }
        let unknown =
            refused_open(fixture.open_message(BranchId::from(uuid::Uuid::now_v7()))).await;
        assert_eq!(unknown.code(), Code::NotFound);

        let mut client = fixture.open_on(&service, fixture.branch).await;
        client
            .send(Msg::Entry(lock_v1::Entry {
                file_id: Bytes::from_static(&[1; 17]),
                node_id: fixture.files[0].1,
            }))
            .await;
        let status = client.failure().await;
        assert_eq!(status.code(), Code::InvalidArgument);
        assert_eq!(error_info(&status), (invalid_format, "file_id".to_string()));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_keeps_each_entry_s_reservation_and_no_outcome() {
    run(|| async {
        let fixture = Fixture::new(8_192).await;
        fixture.seed_caught_up(None).await;
        let service = fixture.service();
        let mut client = fixture.open_on(&service, fixture.branch).await;
        for index in 0..fixture.files.len() {
            fixture.entry(&client, index).await;
        }
        client.confirm().await;
        let (results, confirmed) = client.confirmed().await;
        assert_eq!(confirmed.granted as usize, fixture.files.len());
        assert_eq!(results.len(), fixture.files.len());
        assert!(client.ends().await);
        let (entries, bytes) = service.kept_for_entries();
        assert_eq!(entries, fixture.files.len());
        let per_entry = bytes / entries;
        println!("an acquisition stream keeps {per_entry} bytes for each of its {entries} entries");
        assert!(
            per_entry < size_of::<Reservation>() + size_of::<Latest>(),
            "{per_entry} bytes an entry, against a reservation of {} and a chain latest of {}",
            size_of::<Reservation>(),
            size_of::<Latest>()
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_indeterminate_entry_is_granted_past_strict_only_by_the_override() {
    run(|| async {
        let mut fixture = Fixture::new(1).await;
        let chain = fixture.revision_off_the_branch().await;
        let budget = lore_revision::revision::caught_up::HOP_BUDGET as u64;
        for edit in 1..=budget + 2 {
            fixture.change_files(0..1, edit << 16).await;
        }
        fixture.seed_behind_at(0, chain).await;
        let recorder = Recorder::new();
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.authorizer = Tier::Resource.authorizer();
        let service = LoreCausalLockService::with_instruments(
            parts,
            NonZeroUsize::new(4).unwrap(),
            AcquireLimits::default(),
            &recorder,
        );
        let repository = fixture.repository;

        let mut client = fixture
            .open(
                &service,
                fixture.open_message(fixture.branch),
                move |request| as_user(request, repository, "alice", &["read", "write"]),
            )
            .await
            .expect("the acquisition opens");
        fixture.entry(&client, 0).await;
        client.end_of_entries().await;
        let denied = client.result().await;
        assert_eq!(outcome(&denied), Outcome::Granted);
        assert_eq!(denied.strict_outcome(), Outcome::Indeterminate);
        assert_eq!(
            denied.scope_id,
            Bytes::copy_from_slice(fixture.scope().data())
        );
        drop(client);
        until(|| async { fixture.holder(0).await.is_none() }).await;

        let overriding = lock_v1::Open {
            override_indeterminate: true,
            ..fixture.open_message(fixture.branch)
        };
        let mut client = fixture
            .open(&service, overriding, move |request| {
                as_user(request, repository, "alice", &["read", "write", "admin"])
            })
            .await
            .expect("the acquisition opens");
        fixture.entry(&client, 0).await;
        client.confirm().await;
        let (results, confirmed) = client.confirmed().await;
        assert_eq!(outcome(&results[0]), Outcome::Granted);
        assert_eq!(results[0].strict_outcome(), Outcome::Granted);
        assert!(results[0].scope_id.is_empty());
        assert_eq!(confirmed.granted, 1);
        until(|| async {
            recorder.counter_by("test.acquire.override_indeterminate", "named_owner")
                == vec![("false".to_string(), 1)]
        })
        .await;
        until(|| async {
            recorder.counter_by("test.advisory.allowed", "outcome")
                == vec![("indeterminate".to_string(), 1)]
        })
        .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_grant_names_the_off_protocol_edit_its_chain_latest_records() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let off = OffProtocol {
            revision: Hash::from_u64(0x0ff),
            branch: BranchId::from(uuid::Uuid::now_v7()),
            at: 7,
        };
        fixture.seed_caught_up(Some(off)).await;
        let expected = Some(lock_v1::OffProtocol {
            revision: Bytes::copy_from_slice(off.revision.data()),
            branch: Bytes::copy_from_slice(off.branch.data()),
            at: off.at,
        });
        let service = fixture.service();
        let mut client = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&client, 0).await;
        let result = client.result().await;
        assert_eq!(outcome(&result), Outcome::Granted);
        assert_eq!(result.off_protocol, expected);
        client.confirm().await;
        assert_eq!(client.confirmed().await.1.granted, 1);

        let mut again = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&again, 0).await;
        let held = again.result().await;
        assert_eq!(outcome(&held), Outcome::Granted);
        assert!(held.already_held);
        assert_eq!(
            held.off_protocol, expected,
            "a lock already held names it too"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_the_branch_deleted_is_granted_only_where_it_carries_the_concluded_delete() {
    run(|| async {
        let mut fixture = Fixture::new(1).await;
        let client_revision = fixture.revision;
        let (file, node, _) = fixture.files[0];
        let content = in_memory::revision_state(&fixture.context(), client_revision)
            .await
            .node(fixture.context(), node)
            .await
            .expect("the node reads")
            .address
            .hash;
        let writer = in_memory::repository_in(
            fixture.immutable.clone(),
            fixture.mutable.clone(),
            fixture.repository,
        );
        let state = State::new();
        in_memory::add(
            &state,
            writer.clone(),
            ROOT_NODE,
            in_memory::file("z.bin"),
            "z.bin",
        )
        .await;
        let deleted = in_memory::commit(&writer, &state, client_revision, fixture.branch).await;
        fixture.revision = deleted;
        let service = fixture.service();
        let open = lock_v1::Open {
            revision: Bytes::copy_from_slice(client_revision.data()),
            ..fixture.open_message(fixture.branch)
        };
        let acquire = || async {
            let mut client = fixture
                .open(&service, open.clone(), |request| request)
                .await
                .expect("the acquisition opens");
            fixture.entry(&client, 0).await;
            client.confirm().await;
            client.confirmed().await
        };

        let (results, confirmed) = acquire().await;
        assert_eq!(outcome(&results[0]), Outcome::NotInBranch);
        assert_eq!(confirmed.granted, 0);
        assert!(fixture.holder(0).await.is_none());

        fixture
            .store
            .set_if_absent(
                fixture.repository,
                fixture.scope(),
                &[Seed {
                    key: fixture.key(file),
                    file,
                    latest: Latest {
                        revision: client_revision,
                        content,
                        deleted: Some(deleted),
                        off_protocol: None,
                        kept: Kept::No,
                    },
                }],
            )
            .await
            .expect("the tombstone seeds");
        let (results, confirmed) = acquire().await;
        assert_eq!(outcome(&results[0]), Outcome::Granted);
        assert_eq!(results[0].strict_outcome(), Outcome::Granted);
        assert_eq!(confirmed.granted, 1);
        let holder = fixture.holder(0).await.expect("the file is locked");
        assert_eq!(holder.granted_content, None);
        assert_eq!(holder.resolved_revision, client_revision);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_store_failure_mid_stream_ends_it_as_a_throttle_or_unavailable() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        for (error, code, reason) in [
            (
                (|| lore_base::error::SlowDown.into()) as fn() -> lore_revision::lock::LockError,
                Code::ResourceExhausted,
                None,
            ),
            (
                || lore_base::error::Unavailable.into(),
                Code::Unavailable,
                Some(ErrorReason::LockStoreUnavailable),
            ),
        ] {
            let store = Arc::new(FaultyCausalStore {
                inner: fixture.store.clone(),
                fault: Fault::ReserveFails(error),
            });
            let service = Fixture::service_with(
                fixture.parts(CausalStore::Plugin(store)),
                AcquireLimits::default(),
            );
            let mut client = fixture.open_on(&service, fixture.branch).await;
            fixture.entry(&client, 0).await;
            let status = client.failure().await;
            assert_eq!(status.code(), code);
            assert_eq!(
                lore_proto::lore::error::v1::lore_error_info(&status).map(|(reason, _)| reason),
                reason
            );
        }
    })
    .await;
}

/// A reservation the store applies and answers with a failure ends the stream with that failure,
/// and the stream's end cancels it, so the store holds no lock on the file.
#[tokio::test(flavor = "multi_thread")]
async fn a_reservation_the_store_applies_and_fails_is_cancelled_as_the_stream_ends() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let store = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::ReserveAppliesThenFails(|| lore_base::error::Unavailable.into()),
        });
        let service = Fixture::service_with(
            fixture.parts(CausalStore::Plugin(store)),
            AcquireLimits::default(),
        );
        let mut client = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&client, 0).await;
        assert_eq!(client.failure().await.code(), Code::Unavailable);
        assert!(
            fixture.holder(0).await.is_none(),
            "the store holds the reservation its failed write applied"
        );
    })
    .await;
}

/// A stream whose yield's cancel fails ends with that failure, and the stream's end cancels the
/// keys the failed cancel left, so the store holds no lock on the file the stream reserved.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_whose_yield_cancel_fails_cancels_the_keys_it_left_as_it_ends() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let store = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::CancelFailsOnce(std::sync::atomic::AtomicBool::new(true)),
        });
        let service = Fixture::service_with(
            fixture.parts(CausalStore::Plugin(store)),
            AcquireLimits::default(),
        );
        let other = fixture.another_branch("other").await;
        let mut older = fixture.open_on(&service, other).await;
        fixture.entry(&older, 1).await;
        assert_eq!(outcome(&older.result().await), Outcome::Granted);

        let mut newer = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&newer, 0).await;
        assert_eq!(outcome(&newer.result().await), Outcome::Granted);
        fixture.entry(&newer, 1).await;
        assert_eq!(newer.failure().await.code(), Code::Internal);
        assert!(
            fixture.holder(0).await.is_none(),
            "the key the failed cancel left is cancelled as the stream ends"
        );
    })
    .await;
}

/// The cancel that ends a stream leaves out a denial the stream cancelled already, though a failed
/// cancel of a later yield left the store maybe holding its key again.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_s_last_cancel_leaves_out_a_denial_it_cancelled_already() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let other = fixture.another_branch("other").await;
        let legacy = Arc::new(LocalLockStore::default());
        legacy
            .lock_resources(
                "dave",
                fixture.repository,
                &[assemble_resource_for_path(&fixture.files[0].2, other)],
            )
            .await
            .expect("the legacy lock is taken");
        let store = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::CancelFailsSecond(Mutex::default()),
        });
        let mut parts = fixture.parts(CausalStore::Plugin(store.clone()));
        parts.legacy = Some(legacy as Arc<dyn LockStore>);
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let mut older = fixture.open_on(&service, other).await;
        fixture.entry(&older, 1).await;
        assert_eq!(outcome(&older.result().await), Outcome::Granted);

        let mut newer = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&newer, 0).await;
        assert_eq!(outcome(&newer.result().await), Outcome::Contention);
        fixture.entry(&newer, 1).await;
        assert_eq!(newer.failure().await.code(), Code::Internal);
        let denied = fixture.key(fixture.files[0].0);
        let Fault::CancelFailsSecond(calls) = &store.fault else {
            unreachable!()
        };
        let calls = calls.lock().unwrap().clone();
        assert!(calls[0].contains(&denied), "the denial is cancelled first");
        assert!(
            calls.iter().skip(2).all(|keys| !keys.contains(&denied)),
            "the last cancel sends the cancelled denial again: {calls:?}"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_that_fails_cancels_its_reservations_before_it_answers_the_failure() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let store = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::SlowCancel(Duration::from_millis(300)),
        });
        let service = Fixture::service_with(
            fixture.parts(CausalStore::Plugin(store)),
            AcquireLimits::default(),
        );
        let mut client = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&client, 1).await;
        assert_eq!(outcome(&client.result().await), Outcome::Granted);
        fixture.entry(&client, 0).await;
        assert_eq!(client.failure().await.code(), Code::FailedPrecondition);
        assert!(
            fixture.holder(1).await.is_none(),
            "the reservation is cancelled by the time the client reads the failure"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_denial_whose_cancel_fails_is_cancelled_as_the_stream_ends() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let legacy = Arc::new(LocalLockStore::default());
        let other = fixture.another_branch("other").await;
        legacy
            .lock_resources(
                "dave",
                fixture.repository,
                &[assemble_resource_for_path(&fixture.files[0].2, other)],
            )
            .await
            .expect("the legacy lock is taken");
        let store = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::CancelFailsOnce(std::sync::atomic::AtomicBool::new(true)),
        });
        let mut parts = fixture.parts(CausalStore::Plugin(store));
        parts.legacy = Some(legacy as Arc<dyn LockStore>);
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let mut client = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&client, 0).await;
        assert_eq!(client.failure().await.code(), Code::Internal);
        tokio::time::timeout(Duration::from_secs(5), async {
            while fixture.holder(0).await.is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the denied reservation is cancelled once the stream ends");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_runtime_flush_at_shutdown_waits_for_a_stream_s_notification() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let (entered, entering) = std::sync::mpsc::channel::<()>();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = Arc::new(Mutex::new(released));
        let mut notification = MockNotificationSender::new();
        notification
            .expect_resource_locked()
            .returning(move |_, _, _, _| {
                let _ = entered.send(());
                let _ = released.lock().unwrap().recv();
            });
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.notification = Arc::new(notification);
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let mut client = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&client, 0).await;
        client.confirm().await;
        assert_eq!(client.confirmed().await.1.granted, 1);
        assert!(client.ends().await);
        drop(client);
        let entering = Mutex::new(entering);
        until(|| async { entering.lock().unwrap().try_recv().is_ok() }).await;

        let mut flush = Box::pin(lore_base::runtime::runtime_flush_guarded());
        assert!(
            futures::FutureExt::now_or_never(&mut flush).is_none(),
            "the flush waits for the stream sending its notification"
        );
        release.send(()).expect("the notification waits");
        tokio::time::timeout(ANSWER_WAIT, flush)
            .await
            .expect("the flush ends once the notification is sent");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_keeps_its_permit_until_it_has_sent_its_notification() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = Arc::new(Mutex::new(released));
        let mut notification = MockNotificationSender::new();
        notification
            .expect_resource_locked()
            .returning(move |_, _, _, _| {
                let _ = released.lock().unwrap().recv();
            });
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.notification = Arc::new(notification);
        let service = LoreCausalLockService::new(
            parts,
            NonZeroUsize::new(1).unwrap(),
            AcquireLimits::default(),
        );
        let mut client = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&client, 0).await;
        client.confirm().await;
        assert_eq!(client.confirmed().await.1.granted, 1);
        assert!(client.ends().await);
        let refused = fixture
            .raw(
                &service,
                vec![Some(Msg::Open(fixture.open_message(fixture.branch)))],
            )
            .await
            .err()
            .expect("a stream sending its notification still counts against the cap");
        assert_eq!(refused.code(), Code::ResourceExhausted);
        release.send(()).expect("the notification waits");
        until(|| async {
            fixture
                .open(&service, fixture.open_message(fixture.branch), |request| {
                    request
                })
                .await
                .is_ok()
        })
        .await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn open_refuses_an_archived_branch_as_not_found() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let service = fixture.service();
        let archived = BranchId::from(uuid::Uuid::now_v7());
        branch::create(
            fixture.context(),
            &get_write_token(),
            archived,
            "archived",
            branch::default_category(),
            "creator",
            1,
            vec![lore_base::types::BranchPoint {
                branch: fixture.branch,
                revision: fixture.revision,
            }],
            false,
            false,
        )
        .await
        .expect("the branch is created");
        branch::archive_local(fixture.context(), archived)
            .await
            .expect("the branch archives");
        let refused = fixture
            .open(&service, fixture.open_message(archived), |request| request)
            .await
            .err()
            .expect("the acquisition is refused");
        assert_eq!(refused.code(), Code::NotFound);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn open_answers_a_failed_read_of_the_branch_as_unavailable() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.mutable_store = crate::store::test_support::FailingLoadStore::all(
            fixture.mutable.clone(),
            lore_storage::StoreError::from(lore_base::error::Disconnected),
        );
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let refused = fixture
            .open(&service, fixture.open_message(fixture.branch), |request| {
                request
            })
            .await
            .err()
            .expect("the acquisition is refused");
        assert_eq!(refused.code(), Code::Unavailable);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn open_answers_a_failed_read_of_the_repository_s_metadata_as_unavailable() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        let (key, _) = lore_revision::repository::mutable_key(
            lore_revision::repository::SALT_LORE,
            lore_revision::repository::METADATA,
            fixture.repository,
        );
        parts.mutable_store = crate::store::test_support::FailingLoadStore::for_key(
            fixture.mutable.clone(),
            key,
            lore_storage::StoreError::from(lore_base::error::Disconnected),
        );
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let refused = fixture
            .open(&service, fixture.open_message(fixture.branch), |request| {
                request
            })
            .await
            .err()
            .expect("the acquisition is refused");
        assert_eq!(refused.code(), Code::Unavailable);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn open_answers_a_failed_read_of_the_branch_s_name_mapping_as_unavailable() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.mutable_store = crate::store::test_support::FailingLoadStore::for_key(
            fixture.mutable.clone(),
            lore_storage::hash::hash_function_arg(
                lore_revision::repository::SALT_LORE,
                branch::ID,
                "main",
            ),
            lore_storage::StoreError::from(lore_base::error::Disconnected),
        );
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let refused = fixture
            .open(&service, fixture.open_message(fixture.branch), |request| {
                request
            })
            .await
            .err()
            .expect("the acquisition is refused");
        assert_eq!(refused.code(), Code::Unavailable);
    })
    .await;
}
