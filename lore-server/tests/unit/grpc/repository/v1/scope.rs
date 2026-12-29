// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The scope verbs of the repository service: what each answers, what each refuses, and who may
//! call it, with authentication on and off.
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use futures::StreamExt;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::BranchPoint;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_proto::lore::model::v1 as model_v1;
use lore_proto::lore::notification;
use lore_proto::lore::repository::v1::ScopeArchiveRequest;
use lore_proto::lore::repository::v1::ScopeCreateRequest;
use lore_proto::lore::repository::v1::ScopeGetRequest;
use lore_proto::lore::repository::v1::ScopePurgeRequest;
use lore_proto::lore::repository::v1::ScopeRenameRequest;
use lore_proto::lore::repository::v1::scope_get_request::Query;
use lore_proto::lore::revision::v1 as revision_v1;
use lore_revision::branch;
use lore_revision::branch::CreateScope;
use lore_revision::branch::record;
use lore_revision::lock::causal::CausalLockStore;
use lore_revision::lock::causal::Clock;
use lore_revision::lock::causal::FileKey;
use lore_revision::lock::causal::Kept;
use lore_revision::lock::causal::Latest;
use lore_revision::lock::causal::Lease;
use lore_revision::lock::causal::Seed;
use lore_revision::lock::causal::entry_key;
use lore_revision::lock::causal::metrics::CausalLockInstrumentProvider;
use lore_revision::lock::causal::metrics::CausalLockMetrics;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::notification::NotificationSender;
use lore_revision::repository::RepositoryContext;
use lore_revision::runtime::Cancellation;
use lore_revision::scope;
use lore_revision::scope::Refused;
use lore_revision::scope::ScopeId;
use lore_revision::state::allow_all_repositories;
use lore_server::authnz::repository_authorizer::RepositoryAuthorizer;
use lore_server::grpc::get_write_token;
use lore_server::grpc::repository::v1::scope::lifecycle_counter;
use lore_server::grpc::repository::v1::scope_archive;
use lore_server::grpc::repository::v1::scope_create;
use lore_server::grpc::repository::v1::scope_get;
use lore_server::grpc::repository::v1::scope_purge;
use lore_server::grpc::repository::v1::scope_purge::PURGES_AT_ONCE;
use lore_server::grpc::repository::v1::scope_purge::PurgeOutcome;
use lore_server::grpc::repository::v1::scope_purge::PurgesInFlight;
use lore_server::grpc::repository::v1::scope_rename;
use lore_server::grpc::revision;
use lore_server::hooks::HookDispatcher;
use lore_server::lock::causal::CausalStore;
use lore_server::lock::causal::LocalCausalLockStore;
use lore_server::notification::local::NotificationSender as LocalNotificationSender;
use lore_server::util::core_hop::with_request_cancellation;
use lore_storage::KeyType;
use lore_storage::test_util::HookedStore;
use lore_storage::test_util::StoreCall;
use lore_telemetry::InstrumentProvider;
use lore_transport::grpc::REPOSITORY_ID_KEY;
use rand::random;
use tonic::Code;
use tonic::Request;
use tonic::Status;

use super::faulty_causal_store::Fault;
use super::faulty_causal_store::FaultyCausalStore;
use crate::grpc::push_protected::TIERS;
use crate::grpc::push_protected::Tier;
use crate::grpc::push_protected::allow_all;
use crate::log_capture::CapturedLogs;
use crate::notification::testing::MockNotificationSender;
use crate::store::test_support::test_store_create;
use crate::util::shared_read::Recorder;

/// The identity `Tier::with_token` puts in its tokens.
const CALLER: &str = "pusher";
/// The identity of a user other than the caller.
const OTHER_USER: &str = "alice";

#[derive(Clone)]
struct TestInstrumentProvider;

impl InstrumentProvider for TestInstrumentProvider {
    fn namespace(&self) -> &'static str {
        "test"
    }
}

/// The stores of a test, a repository in them, and the caller the requests carry.
struct Fixture {
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
    repository: RepositoryId,
    authorizer: Arc<dyn RepositoryAuthorizer>,
    /// The caller's tier and the actions its token holds, `None` for a request without a token,
    /// as a server without authentication sees it.
    caller: Option<(Tier, &'static [&'static str])>,
    /// The server's causal lock store, `None` as under the lock-store mode `none`.
    causal_lock_store: Option<CausalStore>,
    /// The instruments a purge counts into.
    recorder: Recorder,
    /// The built-in notification sender the scope verbs notify through.
    notifications: Arc<dyn NotificationSender>,
    /// A subscription to the repository's notifications on `notifications`.
    events: tokio::sync::Mutex<tokio::sync::broadcast::Receiver<notification::Event>>,
    /// The purges the fixture's server runs.
    purges: Arc<PurgesInFlight>,
}

impl Fixture {
    /// The server context of the fixture's repository.
    fn context(&self) -> Arc<RepositoryContext> {
        Arc::new(RepositoryContext::new_server_context(
            self.immutable_store.clone(),
            self.mutable_store.clone(),
            self.repository,
            allow_all_repositories(),
        ))
    }

    /// `message` as a request naming the fixture's repository, from the fixture's caller.
    fn request<T>(&self, message: T) -> Request<T> {
        let mut request = Request::new(message);
        request.metadata_mut().insert_bin(
            REPOSITORY_ID_KEY,
            tonic::metadata::BinaryMetadataValue::from_bytes(self.repository.data()),
        );
        match self.caller {
            Some((tier, actions)) => tier.with_token(request, self.repository, actions),
            None => request,
        }
    }

    /// Stores scope `byte` named `name`, created by `creator`, as a create by the library does.
    async fn seed(&self, byte: u8, name: &str, creator: &str) {
        scope::create(self.context(), scope_id(byte), name, creator, 7)
            .await
            .expect("seeding a scope")
            .expect("the seeded scope is new");
    }

    async fn create(&self, byte: u8, name: &str) -> Result<model_v1::Scope, Status> {
        self.create_id(scope_id(byte), name).await
    }

    async fn create_id(&self, id: ScopeId, name: &str) -> Result<model_v1::Scope, Status> {
        let request = self.request(ScopeCreateRequest {
            id: id.into(),
            name: name.to_string(),
        });
        let response = scope_create::handler(
            request,
            &self.authorizer,
            self.immutable_store.clone(),
            self.mutable_store.clone(),
            self.notifications.clone(),
            &lifecycle_counter(&TestInstrumentProvider),
        )
        .await?;
        Ok(response.into_inner().scope.expect("a scope"))
    }

    /// The scope `query` names, by a get that doesn't ask for the live latest count, with the count
    /// the response carries.
    async fn get(&self, query: Query) -> Result<model_v1::Scope, Status> {
        let (scope, count) = self.lookup(query, false).await?;
        assert_eq!(
            count, None,
            "a get that doesn't ask for the count carries none"
        );
        Ok(scope)
    }

    /// The scope `query` names, with the live latest count the response carries to a get that
    /// asks for it.
    async fn get_counted(&self, query: Query) -> Result<(model_v1::Scope, Option<u64>), Status> {
        self.lookup(query, true).await
    }

    /// The scope `query` names, with the live latest count the response carries, by a get that
    /// asks for the count where `live_latest_count` says so.
    async fn lookup(
        &self,
        query: Query,
        live_latest_count: bool,
    ) -> Result<(model_v1::Scope, Option<u64>), Status> {
        let request = self.request(ScopeGetRequest {
            query: Some(query),
            live_latest_count,
        });
        let response = scope_get::handler(
            request,
            &self.authorizer,
            self.immutable_store.clone(),
            self.mutable_store.clone(),
            self.causal_lock_store.as_ref(),
        )
        .await?
        .into_inner();
        Ok((response.scope.expect("a scope"), response.live_latest_count))
    }

    async fn purge(&self, id: ScopeId) -> Result<(), Status> {
        self.purge_through(id, &self.purges).await
    }

    /// A purge of `id` sent to another server over the same stores, which runs purges of its own.
    async fn purge_on_another_server(&self, id: ScopeId) -> Result<(), Status> {
        self.purge_through(id, &Arc::default()).await
    }

    /// A purge of `id` by a server whose running purges are `purges`.
    async fn purge_through(&self, id: ScopeId, purges: &Arc<PurgesInFlight>) -> Result<(), Status> {
        let request = self.request(ScopePurgeRequest { id: id.into() });
        scope_purge::handler(
            request,
            &self.authorizer,
            self.immutable_store.clone(),
            self.mutable_store.clone(),
            self.causal_lock_store.as_ref(),
            self.notifications.clone(),
            &lifecycle_counter(&self.recorder),
            purges,
        )
        .await
        .map(|_| ())
    }

    /// A purge of `id` by a request whose cancellation is `cancellation`.
    async fn purge_cancelled_by(
        &self,
        id: ScopeId,
        cancellation: Cancellation,
    ) -> Result<(), Status> {
        with_request_cancellation(cancellation, self.purge(id)).await
    }

    /// Whether scope `id` keeps its metadata, archived.
    async fn is_archived(&self, id: ScopeId) -> bool {
        scope::get(self.context(), id)
            .await
            .unwrap()
            .expect("the scope keeps its metadata")
            .archived
    }

    /// The creator and the name the metadata of the archived scope `id` holds.
    async fn archived_record(&self, id: ScopeId) -> (String, String) {
        let hash = record::metadata_key::<scope::Scopes>(self.context(), id)
            .await
            .unwrap()
            .expect("the scope keeps its metadata");
        let metadata = record::load_metadata::<scope::ScopeError>(self.context(), hash)
            .await
            .unwrap();
        assert!(self.is_archived(id).await, "the scope is archived");
        let text = |key| metadata.get_string(key).unwrap().to_string();
        (text(branch::CREATOR), text(branch::NAME))
    }

    /// The scope changes the repository's notifications carried since the last call, each scope's
    /// ID and verb, in order. A verb sends its notification before it answers.
    async fn notified(&self) -> Vec<(ScopeId, notification::ScopeVerb)> {
        let mut events = self.events.lock().await;
        let mut changes = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let Some(notification::event::Event::ScopeChanged(changed)) = event.event {
                changes.push((ScopeId::from(&changed.scope_id[..]), changed.verb()));
            }
        }
        changes
    }

    /// How many lifecycle writes the purges counted, by verb, under the namespace of the provider
    /// that records them.
    fn counted(&self) -> Vec<(String, u64)> {
        self.recorder.counter_by(
            &format!("{}.scope.lifecycle", self.recorder.namespace()),
            "verb",
        )
    }

    /// Waits until scope `id` has no metadata, as a purge that ran to its end leaves it.
    async fn until_removed(&self, id: ScopeId) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while scope::get(self.context(), id).await.unwrap().is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the purge runs to its end");
    }

    /// Replaces the causal lock store with one that forwards to it, except where `fault` says.
    fn arm(&mut self, fault: Fault) {
        let inner: Arc<dyn CausalLockStore> = match self.causal_lock_store.take() {
            Some(CausalStore::Local(store)) => store,
            Some(CausalStore::Plugin(store)) => store,
            None => panic!("the fixture has no causal lock store"),
        };
        self.causal_lock_store = Some(CausalStore::Plugin(Arc::new(FaultyCausalStore {
            inner,
            fault,
        })));
    }

    /// The causal lock store, which the fixture has unless a test removed it.
    fn store(&self) -> &CausalStore {
        self.causal_lock_store
            .as_ref()
            .expect("the fixture has a causal lock store")
    }

    /// Creates a branch named `name` in scope `id`, as a create naming the scope does, on a root
    /// branch of its own in the default scope, which a branch can be archived off.
    async fn branch_in(&self, id: ScopeId, name: &str) -> BranchId {
        let root = self
            .create_branch(&format!("{name}-root"), Vec::new(), None)
            .await;
        let stack = vec![BranchPoint {
            branch: root,
            revision: Hash::from([7u8; 32]),
        }];
        self.create_branch(name, stack, Some(id)).await
    }

    /// Creates a branch named `name` with `stack` in scope `id`, or in the default scope.
    async fn create_branch(
        &self,
        name: &str,
        stack: Vec<BranchPoint>,
        id: Option<ScopeId>,
    ) -> BranchId {
        let branch = BranchId::from(uuid::Uuid::now_v7());
        branch::create_at(
            self.context(),
            &get_write_token(),
            branch,
            name,
            "",
            CALLER,
            1,
            stack,
            CreateScope::Named(id),
            false,
            false,
        )
        .await
        .expect("the branch is created");
        branch
    }

    /// Creates a branch named `name` on `parent` through the `lore.revision.v1` handler, naming no
    /// scope, so that it inherits its parent's.
    async fn branch_on(&self, parent: BranchId, name: &str) -> BranchId {
        let branch = BranchId::from(uuid::Uuid::now_v7());
        self.create_on(branch, parent, name)
            .await
            .expect("the branch is created");
        branch
    }

    /// Creates `branch` named `name` on `parent` through the `lore.revision.v1` handler, naming no
    /// scope: a new branch inherits its parent's scope, and an archived one is restored in its own.
    async fn create_on(
        &self,
        branch: BranchId,
        parent: BranchId,
        name: &str,
    ) -> Result<(), Status> {
        let mut notifications = MockNotificationSender::new();
        notifications.expect_branch_created().returning(|_, _| ());
        let parent = BranchPoint {
            branch: parent,
            revision: Hash::from([7u8; 32]),
        };
        let request = self.request(revision_v1::BranchCreateRequest {
            id: branch.into(),
            name: name.into(),
            creator: Some(CALLER.into()),
            category: String::new(),
            stack: vec![model_v1::BranchPoint::from(&parent)],
            scope: None,
        });
        revision::v1::branch_create::handler(
            request,
            &allow_all(),
            self.immutable_store.clone(),
            self.mutable_store.clone(),
            Arc::new(notifications),
            &None,
            &Arc::new(HookDispatcher::empty()),
            &TestInstrumentProvider,
        )
        .await
        .map(drop)
    }

    /// Archives `branch`.
    async fn archive_branch(&self, branch: BranchId) {
        branch::delete(self.context(), branch)
            .await
            .expect("the branch is archived");
    }

    /// Stores `count` latest entries in scope `id`, the first a tombstone and the second a pending
    /// mark where there are that many, and answers their keys.
    async fn seed_entries(&self, id: ScopeId, count: usize) -> Vec<Hash> {
        let mut keys = Vec::with_capacity(count);
        for index in 0..count {
            let file = Context::from(uuid::Uuid::new_v4());
            let key = entry_key(self.repository, id, file);
            if index == 1 {
                self.store()
                    .mark_pending(self.repository, id, &[FileKey { key, file }])
                    .await
                    .unwrap();
            } else {
                let latest = latest((index == 0).then(|| Hash::from([3; 32])));
                self.store()
                    .set_if_absent(self.repository, id, &[Seed { key, file, latest }])
                    .await
                    .unwrap();
            }
            keys.push(key);
        }
        keys
    }

    /// Stores a latest entry in scope `id` for each of `files`.
    async fn seed_files(&self, id: ScopeId, files: &[Context]) {
        let seeds: Vec<Seed> = files
            .iter()
            .map(|&file| Seed {
                key: entry_key(self.repository, id, file),
                file,
                latest: latest(None),
            })
            .collect();
        self.store()
            .set_if_absent(self.repository, id, &seeds)
            .await
            .unwrap();
    }

    /// The id the name mapping of `name` holds, zero for none.
    async fn name_mapping(&self, name: &str) -> ScopeId {
        record::name_mapping::<scope::Scopes>(self.context(), name)
            .await
            .expect("the name mapping reads")
    }

    /// How many keys the causal lock store's scope index lists for scope `id`.
    async fn entries(&self, id: ScopeId) -> usize {
        self.store()
            .scope_entries(self.repository, id)
            .await
            .unwrap()
            .count()
            .await
    }

    async fn rename(&self, id: ScopeId, name: &str) -> Result<model_v1::Scope, Status> {
        let request = self.request(ScopeRenameRequest {
            id: id.into(),
            name: name.to_string(),
        });
        let response = scope_rename::handler(
            request,
            &self.authorizer,
            self.immutable_store.clone(),
            self.mutable_store.clone(),
            self.notifications.clone(),
            &lifecycle_counter(&TestInstrumentProvider),
        )
        .await?;
        Ok(response.into_inner().scope.expect("a scope"))
    }

    async fn archive(&self, id: ScopeId) -> Result<model_v1::Scope, Status> {
        let request = self.request(ScopeArchiveRequest { id: id.into() });
        let response = scope_archive::handler(
            request,
            &self.authorizer,
            self.immutable_store.clone(),
            self.mutable_store.clone(),
            self.notifications.clone(),
            &lifecycle_counter(&TestInstrumentProvider),
        )
        .await?;
        Ok(response.into_inner().scope.expect("a scope"))
    }
}

/// The scope id made of `byte`.
fn scope_id(byte: u8) -> ScopeId {
    ScopeId::from([byte; 16])
}

/// A latest entry a test seeds, a tombstone where `deleted` names the deleting revision.
fn latest(deleted: Option<Hash>) -> Latest {
    Latest {
        revision: Hash::from([1; 32]),
        content: Hash::from([2; 32]),
        deleted,
        off_protocol: None,
        kept: Kept::No,
    }
}

/// Runs `test` on a fixture whose requests carry `caller`'s token, or none.
async fn with_fixture<F, Fut>(caller: Option<(Tier, &'static [&'static str])>, test: F)
where
    F: FnOnce(Fixture) -> Fut,
    Fut: Future<Output = ()>,
{
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");
    let repository = random::<RepositoryId>();
    let notifications = Arc::new(LocalNotificationSender::default());
    let fixture = Fixture {
        immutable_store,
        mutable_store,
        repository,
        authorizer: caller.map_or_else(allow_all, |(tier, _)| tier.authorizer()),
        caller,
        causal_lock_store: Some(CausalStore::Local(Arc::new(LocalCausalLockStore::new(
            Lease::default(),
            Clock::system(),
            CausalLockMetrics::new(&CausalLockInstrumentProvider),
        )))),
        recorder: Recorder::new(),
        notifications: notifications.clone(),
        events: tokio::sync::Mutex::new(notifications.register(repository)),
        purges: Arc::default(),
    };
    Box::pin(LORE_CONTEXT.scope(execution, test(fixture))).await;
}

/// The code `result` failed with.
fn code<T: std::fmt::Debug>(result: Result<T, Status>) -> Code {
    result.expect_err("the call is refused").code()
}

#[tokio::test]
async fn a_created_scope_reads_by_id_and_by_name() {
    with_fixture(None, async |fixture| {
        let created = fixture.create(1, "Release").await.unwrap();
        assert_eq!(created.id, scope_id(1).data().as_slice());
        assert_eq!(created.name, "Release");
        assert!(created.created > 0);
        assert!(!created.archived);
        assert_eq!(
            fixture.get(Query::Id(scope_id(1).into())).await.unwrap(),
            created
        );
        assert_eq!(
            fixture
                .get(Query::Name("RELEASE".to_string()))
                .await
                .unwrap(),
            created
        );
    })
    .await;
}

#[tokio::test]
async fn the_creator_is_the_callers_identity() {
    for tier in TIERS {
        with_fixture(Some((tier, &["write"])), async |fixture| {
            assert_eq!(fixture.create(1, "release").await.unwrap().creator, CALLER);
        })
        .await;
    }
}

#[tokio::test]
async fn a_repeated_create_answers_the_scope_and_a_different_one_is_refused() {
    with_fixture(None, async |fixture| {
        let created = fixture.create(1, "release").await.unwrap();
        assert_eq!(fixture.create(1, "release").await.unwrap(), created);
        assert_eq!(code(fixture.create(1, "other").await), Code::AlreadyExists);
        assert_eq!(
            code(fixture.create(2, "Release").await),
            Code::AlreadyExists
        );
    })
    .await;
}

#[tokio::test]
async fn a_reserved_or_invalid_name_or_id_is_an_invalid_argument() {
    with_fixture(None, async |fixture| {
        for name in ["", "default", "DEFAULT"] {
            assert_eq!(
                code(fixture.create(1, name).await),
                Code::InvalidArgument,
                "{name:?}"
            );
        }
        assert_eq!(code(fixture.create(0, "zero").await), Code::InvalidArgument);
        assert_eq!(
            code(
                fixture
                    .create_id(scope::default_scope_id(fixture.repository), "other")
                    .await
            ),
            Code::InvalidArgument
        );
        fixture.create(1, "release").await.unwrap();
        assert_eq!(
            code(fixture.rename(scope_id(1), "Default").await),
            Code::InvalidArgument
        );
    })
    .await;
}

#[tokio::test]
async fn the_default_scope_answers_without_a_record_and_takes_no_write() {
    with_fixture(None, async |fixture| {
        let default = scope::default_scope_id(fixture.repository);
        for query in [
            Query::Id(default.into()),
            Query::Name("default".to_string()),
            Query::Name("DeFault".to_string()),
        ] {
            let found = fixture.get(query).await.unwrap();
            assert_eq!(found.id, default.data().as_slice());
            assert_eq!(found.name, "default");
            assert_eq!((found.creator.as_str(), found.created), ("", 0));
            assert!(!found.archived);
        }
        assert_eq!(
            code(fixture.rename(default, "other").await),
            Code::FailedPrecondition
        );
        assert_eq!(
            code(fixture.archive(default).await),
            Code::FailedPrecondition
        );
    })
    .await;
}

#[tokio::test]
async fn a_rename_shows_in_get_and_frees_the_old_name() {
    with_fixture(None, async |fixture| {
        fixture.create(1, "release").await.unwrap();
        let renamed = fixture.rename(scope_id(1), "shipped").await.unwrap();
        assert_eq!(renamed.name, "shipped");
        assert_eq!(
            fixture.get(Query::Id(scope_id(1).into())).await.unwrap(),
            renamed
        );
        assert_eq!(
            code(fixture.get(Query::Name("release".to_string())).await),
            Code::NotFound
        );
        fixture.create(2, "release").await.unwrap();
        assert_eq!(
            code(fixture.rename(scope_id(2), "SHIPPED").await),
            Code::AlreadyExists
        );
    })
    .await;
}

#[tokio::test]
async fn an_archived_scope_reads_by_id_only() {
    with_fixture(None, async |fixture| {
        fixture.create(1, "release").await.unwrap();
        let archived = fixture.archive(scope_id(1)).await.unwrap();
        assert!(archived.archived);
        assert_eq!(archived.name, "");
        assert_eq!(
            fixture.get(Query::Id(scope_id(1).into())).await.unwrap(),
            archived
        );
        assert_eq!(
            code(fixture.get(Query::Name("release".to_string())).await),
            Code::NotFound
        );
    })
    .await;
}

/// A create of an archived scope's id restores the scope, keeping its creator and creation time,
/// and a repeat of it answers the scope. A rename of an archived scope is refused.
#[tokio::test]
async fn a_create_of_an_archived_scopes_id_restores_it_and_a_rename_is_refused() {
    with_fixture(None, async |fixture| {
        let created = fixture.create(1, "release").await.unwrap();
        fixture.archive(scope_id(1)).await.unwrap();
        assert_eq!(
            code(fixture.rename(scope_id(1), "other").await),
            Code::FailedPrecondition
        );
        let restored = fixture.create(1, "revived").await.unwrap();
        assert_eq!(
            restored,
            model_v1::Scope {
                name: "revived".to_string(),
                ..created
            }
        );
        assert_eq!(
            fixture
                .get(Query::Name("revived".to_string()))
                .await
                .unwrap(),
            restored
        );
        assert_eq!(fixture.create(1, "revived").await.unwrap(), restored);
        assert_eq!(code(fixture.create(1, "other").await), Code::AlreadyExists);
    })
    .await;
}

#[tokio::test]
async fn a_restore_under_a_taken_name_is_refused() {
    with_fixture(None, async |fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.archive(scope_id(1)).await.unwrap();
        fixture.create(2, "release").await.unwrap();
        assert_eq!(
            code(fixture.create(1, "release").await),
            Code::AlreadyExists
        );
        assert!(
            fixture
                .get(Query::Id(scope_id(1).into()))
                .await
                .unwrap()
                .archived
        );
    })
    .await;
}

#[tokio::test]
async fn a_write_or_get_of_an_unknown_scope_is_not_found() {
    with_fixture(None, async |fixture| {
        let unknown = scope_id(9);
        assert_eq!(
            code(fixture.get(Query::Id(unknown.into())).await),
            Code::NotFound
        );
        assert_eq!(code(fixture.rename(unknown, "other").await), Code::NotFound);
        assert_eq!(code(fixture.archive(unknown).await), Code::NotFound);
    })
    .await;
}

/// Renames, archives and restores, with a create of its id, scope 1, which `creator` created, as
/// the fixture's caller.
async fn administer(fixture: &Fixture, creator: &str) -> Result<(), Status> {
    fixture.seed(1, "release", creator).await;
    fixture.rename(scope_id(1), "shipped").await?;
    fixture.archive(scope_id(1)).await?;
    fixture.create(1, "revived").await?;
    Ok(())
}

/// A create needs write access, the one that restores a scope included, so the callers hold it.
#[tokio::test]
async fn owner_or_admin_administers_a_scope_another_user_created() {
    for tier in TIERS {
        for actions in [&["owner", "write"][..], &["admin", "write"][..]] {
            with_fixture(Some((tier, actions)), async |fixture| {
                administer(&fixture, OTHER_USER)
                    .await
                    .unwrap_or_else(|err| panic!("{tier:?} {actions:?}: {err}"));
            })
            .await;
        }
    }
}

/// Renaming and archiving a scope need administration alone, and a create, one that restores a
/// scope included, needs write access. The global tier grants `write` to every token holder, so
/// only the per-repository tiers have a caller without it.
#[tokio::test]
async fn owner_or_admin_without_write_renames_and_archives_but_does_not_restore() {
    for tier in [Tier::Resource, Tier::AuthClient] {
        for actions in [&["owner"][..], &["admin"][..]] {
            with_fixture(Some((tier, actions)), async |fixture| {
                fixture.seed(1, "release", OTHER_USER).await;
                fixture
                    .rename(scope_id(1), "shipped")
                    .await
                    .unwrap_or_else(|err| panic!("{tier:?} {actions:?}: {err}"));
                fixture
                    .archive(scope_id(1))
                    .await
                    .unwrap_or_else(|err| panic!("{tier:?} {actions:?}: {err}"));
                assert_eq!(
                    code(fixture.create(1, "revived").await),
                    Code::PermissionDenied,
                    "{tier:?} {actions:?}"
                );
            })
            .await;
        }
    }
}

#[tokio::test]
async fn the_creator_administers_its_scope_with_write() {
    for tier in TIERS {
        with_fixture(Some((tier, &["write"])), async |fixture| {
            administer(&fixture, CALLER)
                .await
                .unwrap_or_else(|err| panic!("{tier:?}: {err}"));
        })
        .await;
    }
}

/// A create that restores a scope needs write access alone, as a create of an archived branch's
/// id does.
#[tokio::test]
async fn write_restores_but_does_not_rename_or_archive_a_scope_another_user_created() {
    for tier in TIERS {
        with_fixture(Some((tier, &["read", "write"])), async |fixture| {
            fixture.seed(1, "release", OTHER_USER).await;
            assert_eq!(
                code(fixture.rename(scope_id(1), "shipped").await),
                Code::PermissionDenied,
                "{tier:?}"
            );
            assert_eq!(
                code(fixture.archive(scope_id(1)).await),
                Code::PermissionDenied,
                "{tier:?}"
            );
            scope::archive(fixture.context(), scope_id(1))
                .await
                .unwrap()
                .unwrap();
            fixture
                .create(1, "revived")
                .await
                .unwrap_or_else(|err| panic!("{tier:?}: {err}"));
            fixture
                .create(2, "mine")
                .await
                .unwrap_or_else(|err| panic!("{tier:?}: {err}"));
        })
        .await;
    }
}

/// A caller whose token holds no grant on the repository, its only resource entry naming another
/// repository, reads no scope, by ID or by name. Any grant on a repository implies `read`, so only
/// such a token is refused.
#[tokio::test]
async fn a_caller_without_a_grant_on_the_repository_reads_no_scope() {
    with_fixture(Some((Tier::Resource, &["read"])), async |fixture| {
        fixture.seed(1, "release", CALLER).await;
        for query in [
            Query::Id(scope_id(1).into()),
            Query::Name("release".to_string()),
        ] {
            let mut request = Request::new(ScopeGetRequest {
                query: Some(query),
                live_latest_count: true,
            });
            request.metadata_mut().insert_bin(
                REPOSITORY_ID_KEY,
                tonic::metadata::BinaryMetadataValue::from_bytes(fixture.repository.data()),
            );
            let request = Tier::Resource.with_token(request, random::<RepositoryId>(), &["read"]);
            let read = scope_get::handler(
                request,
                &fixture.authorizer,
                fixture.immutable_store.clone(),
                fixture.mutable_store.clone(),
                fixture.causal_lock_store.as_ref(),
            )
            .await;
            assert_eq!(code(read), Code::PermissionDenied);
        }
    })
    .await;
}

/// The default scope is refused before any authorization: a caller with `write`, who administers
/// only the scopes it created, and one with `read` alone, who administers none, both find that the
/// default scope takes no rename and no archive.
#[tokio::test]
async fn the_default_scope_is_refused_before_any_authorization() {
    let write: &'static [&'static str] = &["write"];
    let read: &'static [&'static str] = &["read"];
    for (tier, actions) in [
        (Tier::Resource, write),
        (Tier::AuthClient, write),
        (Tier::Resource, read),
        (Tier::AuthClient, read),
    ] {
        with_fixture(Some((tier, actions)), async |fixture| {
            let default = scope::default_scope_id(fixture.repository);
            assert_eq!(
                code(fixture.rename(default, "renamed").await),
                Code::FailedPrecondition,
                "{tier:?} {actions:?}"
            );
            assert_eq!(
                code(fixture.archive(default).await),
                Code::FailedPrecondition,
                "{tier:?} {actions:?}"
            );
        })
        .await;
    }
}

/// The global tier grants `write` to every token holder, so only the per-repository tiers have a
/// caller with `read` alone.
#[tokio::test]
async fn read_alone_reads_scopes_and_writes_none() {
    for tier in [Tier::Resource, Tier::AuthClient] {
        with_fixture(Some((tier, &["read"])), async |fixture| {
            fixture.seed(1, "release", CALLER).await;
            fixture
                .get(Query::Id(scope_id(1).into()))
                .await
                .unwrap_or_else(|err| panic!("{tier:?}: {err}"));
            assert_eq!(
                code(fixture.create(2, "other").await),
                Code::PermissionDenied,
                "{tier:?}"
            );
            assert_eq!(
                code(fixture.rename(scope_id(1), "shipped").await),
                Code::PermissionDenied,
                "{tier:?}"
            );
            assert_eq!(
                code(fixture.archive(scope_id(1)).await),
                Code::PermissionDenied,
                "{tier:?}"
            );
        })
        .await;
    }
}

/// Without authentication every caller is `<unknown>` and has `write`, which administers a scope
/// whatever creator it records.
#[tokio::test]
async fn without_authentication_any_caller_administers_a_scope() {
    with_fixture(None, async |fixture| {
        administer(&fixture, OTHER_USER).await.unwrap();
        fixture.create(2, "mine").await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_creator_only_caller_writing_an_unknown_scope_finds_it_not_found() {
    for tier in TIERS {
        with_fixture(Some((tier, &["write"])), async |fixture| {
            assert_eq!(
                code(fixture.archive(scope_id(9)).await),
                Code::NotFound,
                "{tier:?}"
            );
        })
        .await;
    }
}

#[tokio::test]
async fn a_caller_denied_administration_is_refused_before_any_read() {
    for tier in [Tier::Resource, Tier::AuthClient] {
        with_fixture(Some((tier, &["read"])), async |fixture| {
            assert_eq!(
                code(fixture.archive(scope_id(9)).await),
                Code::PermissionDenied,
                "{tier:?}"
            );
        })
        .await;
    }
}

/// A purge removes the scope's metadata and its name mapping: its id reads as unknown, and its
/// name is free for another scope.
#[tokio::test]
async fn a_purge_removes_the_metadata_and_the_name_mapping() {
    with_fixture(None, async |fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.purge(scope_id(1)).await.unwrap();
        assert_eq!(
            scope::get(fixture.context(), scope_id(1)).await.unwrap(),
            None
        );
        assert!(fixture.name_mapping("release").await.is_zero());
        fixture.create(2, "release").await.unwrap();
    })
    .await;
}

/// A purge clears every entry the scope index holds for the scope, more than one batch of them,
/// and leaves another scope's.
#[tokio::test]
async fn a_purge_clears_exactly_the_scopes_entries() {
    with_fixture(None, async |fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.create(2, "other").await.unwrap();
        fixture
            .seed_entries(scope_id(1), 2 * scope_purge::CLEAR_BATCH + 1)
            .await;
        let kept = fixture.seed_entries(scope_id(2), 3).await;
        fixture.purge(scope_id(1)).await.unwrap();
        assert_eq!(fixture.entries(scope_id(1)).await, 0);
        assert_eq!(fixture.entries(scope_id(2)).await, kept.len());
        assert_eq!(
            fixture
                .get_counted(Query::Id(scope_id(2).into()))
                .await
                .unwrap()
                .1,
            Some(3)
        );
    })
    .await;
}

/// An archived scope purges as a live one does.
#[tokio::test]
async fn an_archived_scope_is_purged() {
    with_fixture(None, async |fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.seed_entries(scope_id(1), 2).await;
        fixture.archive(scope_id(1)).await.unwrap();
        fixture.purge(scope_id(1)).await.unwrap();
        assert_eq!(fixture.entries(scope_id(1)).await, 0);
        assert_eq!(
            scope::get(fixture.context(), scope_id(1)).await.unwrap(),
            None
        );
    })
    .await;
}

/// Without a causal lock store a purge still removes the metadata and the name mapping.
#[tokio::test]
async fn without_a_causal_lock_store_a_purge_removes_the_metadata_and_the_name_mapping() {
    with_fixture(None, async |mut fixture| {
        fixture.causal_lock_store = None;
        fixture.create(1, "release").await.unwrap();
        fixture.purge(scope_id(1)).await.unwrap();
        assert_eq!(
            scope::get(fixture.context(), scope_id(1)).await.unwrap(),
            None
        );
        assert!(fixture.name_mapping("release").await.is_zero());
    })
    .await;
}

/// A purge of a scope with no metadata, as one sent again after it succeeded finds it, is not
/// found.
#[tokio::test]
async fn a_purge_of_a_purged_or_unknown_scope_is_not_found() {
    with_fixture(None, async |fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.purge(scope_id(1)).await.unwrap();
        assert_eq!(code(fixture.purge(scope_id(1)).await), Code::NotFound);
        assert_eq!(code(fixture.purge(scope_id(9)).await), Code::NotFound);
    })
    .await;
}

/// The default scope is never purged, whoever asks, and nothing it holds is cleared. The refusal
/// comes before any authorization, so a caller with `read` alone finds it too.
#[tokio::test]
async fn the_default_scope_is_not_purged() {
    for caller in [
        None,
        Some((Tier::Resource, &["owner", "write"][..])),
        Some((Tier::AuthClient, &["admin", "write"][..])),
        Some((Tier::Resource, &["read"][..])),
    ] {
        with_fixture(caller, async |fixture| {
            let default = scope::default_scope_id(fixture.repository);
            fixture.seed_entries(default, 1).await;
            assert_eq!(
                code(fixture.purge(default).await),
                Code::FailedPrecondition,
                "{caller:?}"
            );
            assert_eq!(fixture.entries(default).await, 1, "{caller:?}");
        })
        .await;
    }
}

/// A live branch that names the scope refuses the purge, which leaves the entries and the metadata,
/// and once the branch is archived the purge succeeds.
#[tokio::test]
async fn a_live_branch_naming_the_scope_refuses_the_purge_and_an_archived_one_does_not() {
    with_fixture(None, async |fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.seed_entries(scope_id(1), 2).await;
        let branch = fixture.branch_in(scope_id(1), "release-line").await;
        assert_eq!(
            code(fixture.purge(scope_id(1)).await),
            Code::FailedPrecondition
        );
        assert_eq!(fixture.entries(scope_id(1)).await, 2);
        assert!(
            scope::get(fixture.context(), scope_id(1))
                .await
                .unwrap()
                .expect("the scope keeps its metadata")
                .archived,
            "the refused purge leaves the scope archived"
        );
        fixture.archive_branch(branch).await;
        fixture.purge(scope_id(1)).await.unwrap();
        assert_eq!(fixture.entries(scope_id(1)).await, 0);
    })
    .await;
}

/// A live branch that inherited the scope from its parent refuses the purge, though its parent is
/// archived.
#[tokio::test]
async fn a_live_branch_inheriting_the_scope_refuses_the_purge() {
    with_fixture(None, async |fixture| {
        fixture.create(1, "release").await.unwrap();
        let parent = fixture.branch_in(scope_id(1), "release-line").await;
        let child = fixture.branch_on(parent, "child").await;
        fixture.archive_branch(parent).await;
        assert_eq!(
            code(fixture.purge(scope_id(1)).await),
            Code::FailedPrecondition
        );
        fixture.archive_branch(child).await;
        fixture.purge(scope_id(1)).await.unwrap();
    })
    .await;
}

/// A live branch in another scope doesn't refuse the purge.
#[tokio::test]
async fn a_live_branch_in_another_scope_does_not_refuse_the_purge() {
    with_fixture(None, async |fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.create(2, "other").await.unwrap();
        fixture.branch_in(scope_id(2), "other-line").await;
        fixture.purge(scope_id(1)).await.unwrap();
    })
    .await;
}

/// A purge takes repository administration's full permission: `owner` or `admin` purge a scope,
/// and so does `write` without authentication.
#[tokio::test]
async fn owner_admin_or_unauthenticated_write_purges_a_scope() {
    for tier in TIERS {
        for actions in [&["owner"][..], &["admin"][..]] {
            with_fixture(Some((tier, actions)), async |fixture| {
                fixture.seed(1, "release", OTHER_USER).await;
                fixture
                    .purge(scope_id(1))
                    .await
                    .unwrap_or_else(|err| panic!("{tier:?} {actions:?}: {err}"));
            })
            .await;
        }
    }
    with_fixture(None, async |fixture| {
        fixture.seed(1, "release", OTHER_USER).await;
        fixture.purge(scope_id(1)).await.unwrap();
    })
    .await;
}

/// The creator of a scope who may only write to the repository may not purge it, and the refusal
/// writes nothing.
#[tokio::test]
async fn the_creator_with_write_alone_does_not_purge_its_scope() {
    for tier in TIERS {
        with_fixture(Some((tier, &["read", "write"])), async |fixture| {
            fixture.seed(1, "release", CALLER).await;
            fixture.seed_entries(scope_id(1), 1).await;
            assert_eq!(
                code(fixture.purge(scope_id(1)).await),
                Code::PermissionDenied,
                "{tier:?}"
            );
            assert_eq!(fixture.entries(scope_id(1)).await, 1, "{tier:?}");
            assert!(
                !scope::get(fixture.context(), scope_id(1))
                    .await
                    .unwrap()
                    .expect("the scope keeps its metadata")
                    .archived,
                "{tier:?}"
            );
        })
        .await;
    }
}

/// A get reports how many entries the scope index holds for the scope: latest entries, tombstones
/// and pending marks, and none of another scope's.
#[tokio::test]
async fn a_get_reports_the_live_latest_count() {
    with_fixture(None, async |fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.create(2, "other").await.unwrap();
        fixture.seed_entries(scope_id(1), 4).await;
        fixture.seed_entries(scope_id(2), 1).await;
        for query in [
            Query::Id(scope_id(1).into()),
            Query::Name("release".to_string()),
        ] {
            assert_eq!(fixture.get_counted(query).await.unwrap().1, Some(4));
        }
        let default = Query::Id(scope::default_scope_id(fixture.repository).into());
        assert_eq!(fixture.get_counted(default).await.unwrap().1, Some(0));
    })
    .await;
}

/// Without a causal lock store a get carries no count.
#[tokio::test]
async fn without_a_causal_lock_store_a_get_carries_no_count() {
    with_fixture(None, async |mut fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.causal_lock_store = None;
        assert_eq!(
            fixture
                .get_counted(Query::Id(scope_id(1).into()))
                .await
                .unwrap()
                .1,
            None
        );
    })
    .await;
}

/// A get that doesn't ask for the live latest count doesn't read the causal lock store, so a
/// failing scope index fails only a get that asks for the count.
#[tokio::test]
async fn a_get_that_does_not_ask_for_the_count_does_not_read_the_causal_lock_store() {
    with_fixture(None, async |mut fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.arm(Fault::ScopeEntries);
        fixture.get(Query::Id(scope_id(1).into())).await.unwrap();
        fixture
            .get(Query::Name("release".to_string()))
            .await
            .unwrap();
        assert_eq!(
            code(fixture.get_counted(Query::Id(scope_id(1).into())).await),
            Code::Internal
        );
    })
    .await;
}

/// A purge that completes counts as a purge alone, the archive it starts with included.
#[tokio::test]
async fn a_completed_purge_counts_as_a_purge_alone() {
    with_fixture(None, async |fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.purge(scope_id(1)).await.unwrap();
        assert_eq!(fixture.counted(), [("purge".to_string(), 1)]);
    })
    .await;
}

/// A purge that a live branch refuses after archiving the live scope counts that archive, and one
/// that finds the scope archived already counts nothing.
#[tokio::test]
async fn a_refused_purge_counts_the_archive_it_made() {
    with_fixture(None, async |fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.branch_in(scope_id(1), "release-line").await;
        for _ in 0..2 {
            assert_eq!(
                code(fixture.purge(scope_id(1)).await),
                Code::FailedPrecondition
            );
            assert_eq!(fixture.counted(), [("archive".to_string(), 1)]);
        }
    })
    .await;
}

/// A purge whose clear of the entries fails leaves the scope archived, with its metadata and its
/// entries, and counts the archive it made.
#[tokio::test]
async fn a_purge_that_fails_to_clear_leaves_the_scope_archived() {
    with_fixture(None, async |mut fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.seed_entries(scope_id(1), 2).await;
        fixture.arm(Fault::ClearLatest);
        assert_eq!(code(fixture.purge(scope_id(1)).await), Code::Internal);
        assert!(fixture.is_archived(scope_id(1)).await);
        assert_eq!(fixture.entries(scope_id(1)).await, 2);
        assert_eq!(fixture.counted(), [("archive".to_string(), 1)]);
    })
    .await;
}

/// A scope restored after the purge's archive and before its mark is refused as live at the mark,
/// stays live under the name it was restored with with every entry in place, and the purge counts
/// the archive it made. The restore lands once the archive has released the scope's name, its last
/// write.
#[tokio::test]
async fn a_scope_restored_during_its_purge_is_refused_as_live() {
    with_fixture(None, async |mut fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.seed_entries(scope_id(1), 3).await;
        let (immutable_store, repository) = (fixture.immutable_store.clone(), fixture.repository);
        let restored = Arc::new(AtomicBool::new(false));
        let restores = restored.clone();
        fixture.mutable_store = HookedStore::wrap(
            fixture.mutable_store.clone(),
            |_, _, _| Ok(()),
            Some(Box::new(move |inner, _, call, _, key_type| {
                let released = (call, key_type) == (StoreCall::CompareAndSwap, KeyType::ScopeId)
                    && !restores.swap(true, Ordering::Relaxed);
                let context = Arc::new(RepositoryContext::new_server_context(
                    immutable_store.clone(),
                    inner,
                    repository,
                    allow_all_repositories(),
                ));
                Box::pin(async move {
                    if released {
                        scope::restore(context, scope_id(1), "release")
                            .await
                            .expect("the restore succeeds")
                            .expect("the archived scope is restored");
                    }
                    Ok(())
                })
            })),
        );
        let purged = fixture.purge(scope_id(1)).await;
        assert!(
            restored.load(Ordering::Relaxed),
            "the archive released the name"
        );
        assert_eq!(code(purged), Code::FailedPrecondition);
        assert!(
            !fixture
                .get(Query::Name("release".to_string()))
                .await
                .unwrap()
                .archived
        );
        assert_eq!(fixture.entries(scope_id(1)).await, 3);
        assert_eq!(fixture.counted(), [("archive".to_string(), 1)]);
    })
    .await;
}

/// A restore of a scope its purge has marked as being purged is refused, and the purge completes.
#[tokio::test]
async fn a_restore_of_a_scope_marked_by_its_purge_is_refused_and_the_purge_completes() {
    with_fixture(None, async |mut fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.seed_entries(scope_id(1), 3).await;
        let context = fixture.context();
        fixture.arm(Fault::BeforeClear(Box::new(move || {
            let context = context.clone();
            Box::pin(async move {
                assert_eq!(
                    scope::restore(context, scope_id(1), "release")
                        .await
                        .expect("the restore reads the scope"),
                    Err(Refused::Purging)
                );
            })
        })));
        fixture.purge(scope_id(1)).await.unwrap();
        assert_eq!(fixture.entries(scope_id(1)).await, 0);
        assert!(
            scope::get(fixture.context(), scope_id(1))
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(fixture.counted(), [("purge".to_string(), 1)]);
    })
    .await;
}

/// A purged scope's id creates a fresh scope, under any name.
#[tokio::test]
async fn a_purged_scopes_id_creates_a_fresh_scope() {
    with_fixture(None, async |fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.purge(scope_id(1)).await.unwrap();
        let created = fixture.create(1, "again").await.unwrap();
        assert_eq!((created.name.as_str(), created.archived), ("again", false));
        assert_eq!(
            fixture.get(Query::Id(scope_id(1).into())).await.unwrap(),
            created
        );
    })
    .await;
}

/// The scan for a live branch in the scope reads every live branch, more of them than it reads at
/// once: a live branch in the scope among them refuses the purge.
#[tokio::test]
async fn the_scan_reads_more_live_branches_than_it_reads_at_once() {
    with_fixture(None, async |fixture| {
        fixture.create(1, "release").await.unwrap();
        for index in 0..2 * scope::BRANCH_SCAN_CONCURRENCY {
            fixture
                .create_branch(&format!("default-{index}"), Vec::new(), None)
                .await;
        }
        let branch = fixture.branch_in(scope_id(1), "release-line").await;
        assert_eq!(
            code(fixture.purge(scope_id(1)).await),
            Code::FailedPrecondition
        );
        fixture.archive_branch(branch).await;
        fixture.purge(scope_id(1)).await.unwrap();
    })
    .await;
}

/// A purge whose listing of the live branches gives up part way deletes nothing: it fails, and
/// leaves the scope archived with its metadata and its entries, counting the archive it made.
#[tokio::test]
async fn a_purge_whose_branch_listing_gives_up_deletes_nothing() {
    with_fixture(None, async |mut fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.seed_entries(scope_id(1), 2).await;
        fixture.create_branch("main", Vec::new(), None).await;
        fixture.mutable_store =
            HookedStore::giving_up_listing(fixture.mutable_store.clone(), KeyType::BranchId);
        assert_eq!(
            code(fixture.purge(scope_id(1)).await),
            Code::ResourceExhausted
        );
        assert!(fixture.is_archived(scope_id(1)).await);
        assert_eq!(fixture.entries(scope_id(1)).await, 2);
        assert_eq!(fixture.counted(), [("archive".to_string(), 1)]);
    })
    .await;
}

/// A purge whose request is cancelled before it starts writes nothing: the scope stays live, and
/// nothing is counted.
#[tokio::test]
async fn a_purge_cancelled_before_it_starts_writes_nothing() {
    with_fixture(None, async |fixture| {
        fixture.create(1, "release").await.unwrap();
        let cancellation = Cancellation::new();
        cancellation.cancel();
        assert_eq!(
            code(fixture.purge_cancelled_by(scope_id(1), cancellation).await),
            Code::Cancelled
        );
        assert!(
            !fixture
                .get(Query::Name("release".to_string()))
                .await
                .unwrap()
                .archived
        );
        assert_eq!(fixture.counted(), []);
    })
    .await;
}

/// Holds a purge until the test opens the gate once the request has answered, or for at most thirty
/// seconds, and records that timeout, which [`Self::assert_answered_first`] fails on.
struct AnswerGate {
    answered: tokio::sync::Semaphore,
    timed_out: AtomicBool,
}

impl AnswerGate {
    fn new() -> Self {
        Self {
            answered: tokio::sync::Semaphore::new(0),
            timed_out: AtomicBool::new(false),
        }
    }

    /// Waits until the gate opens, or for thirty seconds, recording that timeout.
    async fn hold(&self) {
        match tokio::time::timeout(std::time::Duration::from_secs(30), self.answered.acquire())
            .await
        {
            Ok(permit) => permit.unwrap().forget(),
            Err(_) => self.timed_out.store(true, Ordering::Relaxed),
        }
    }

    /// Opens the gate, once the request has answered.
    fn open(&self) {
        self.answered
            .add_permits(tokio::sync::Semaphore::MAX_PERMITS);
    }

    /// Asserts that no hold timed out: the request answered before the purge went on.
    fn assert_answered_first(&self) {
        assert!(
            !self.timed_out.load(Ordering::Relaxed),
            "the purge went on before the request answered"
        );
    }
}

/// A purge whose request is cancelled while it reads the live branches' metadata answers
/// `CANCELLED` without waiting for the purge, which runs to its end all the same: the scope is
/// removed with its entries, and the purge is counted. The scan's reads wait until the request has
/// answered.
#[tokio::test]
async fn a_purge_whose_request_is_cancelled_during_its_scan_runs_to_its_end() {
    with_fixture(None, async |mut fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.seed_entries(scope_id(1), 2).await;
        for index in 0..4 {
            fixture
                .create_branch(&format!("default-{index}"), Vec::new(), None)
                .await;
        }
        let cancellation = Cancellation::new();
        let cancel = cancellation.clone();
        let answered = Arc::new(AnswerGate::new());
        let held = answered.clone();
        fixture.mutable_store = HookedStore::wrap(
            fixture.mutable_store.clone(),
            |_, _, _| Ok(()),
            Some(Box::new(move |_, _, call, _, key_type| {
                let read = (call, key_type) == (StoreCall::Load, KeyType::BranchMetadata);
                if read {
                    cancel.cancel();
                }
                let held = held.clone();
                Box::pin(async move {
                    if read {
                        held.hold().await;
                    }
                    Ok(())
                })
            })),
        );
        assert_eq!(
            code(fixture.purge_cancelled_by(scope_id(1), cancellation).await),
            Code::Cancelled
        );
        answered.open();
        fixture.until_removed(scope_id(1)).await;
        answered.assert_answered_first();
        assert_eq!(fixture.entries(scope_id(1)).await, 0);
        assert!(fixture.name_mapping("release").await.is_zero());
        assert_eq!(fixture.counted(), [("purge".to_string(), 1)]);
    })
    .await;
}

/// A purge whose request is cancelled while it clears the entries answers `CANCELLED` without
/// waiting for the purge, which runs to its end all the same: every batch is cleared and the scope
/// removed. The clear waits until the request has answered.
#[tokio::test]
async fn a_purge_whose_request_is_cancelled_during_its_clear_runs_to_its_end() {
    with_fixture(None, async |mut fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture
            .seed_entries(scope_id(1), scope_purge::CLEAR_BATCH + 1)
            .await;
        let cancellation = Cancellation::new();
        let cancel = cancellation.clone();
        let answered = Arc::new(AnswerGate::new());
        let held = answered.clone();
        fixture.arm(Fault::BeforeClear(Box::new(move || {
            cancel.cancel();
            let held = held.clone();
            Box::pin(async move { held.hold().await })
        })));
        assert_eq!(
            code(fixture.purge_cancelled_by(scope_id(1), cancellation).await),
            Code::Cancelled
        );
        answered.open();
        fixture.until_removed(scope_id(1)).await;
        answered.assert_answered_first();
        assert_eq!(fixture.entries(scope_id(1)).await, 0);
        assert_eq!(fixture.counted(), [("purge".to_string(), 1)]);
    })
    .await;
}

/// On a store whose scope index lags nothing, as the in-memory store's, a purge lists the scope
/// once, and waits for nothing before its removal.
#[tokio::test]
async fn a_purge_on_an_index_that_lags_nothing_lists_the_scope_once() {
    with_fixture(None, async |mut fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.seed_entries(scope_id(1), 3).await;
        assert!(fixture.store().scope_index_lag().is_zero());
        let listings = Arc::new(AtomicUsize::new(0));
        let counted = listings.clone();
        fixture.arm(Fault::listing(
            None,
            Box::new(move |_| {
                counted.fetch_add(1, Ordering::Relaxed);
                Box::pin(async {})
            }),
        ));
        fixture.purge(scope_id(1)).await.unwrap();
        assert_eq!(listings.load(Ordering::Relaxed), 1);
        assert_eq!(fixture.entries(scope_id(1)).await, 0);
    })
    .await;
}

/// On a store whose scope index lags its writes, a purge waits out the lag, lists the scope again
/// and clears what that listing finds: an entry written after the first listing is cleared before
/// the scope is removed.
#[tokio::test]
async fn a_purge_on_a_lagging_index_clears_an_entry_its_first_listing_missed() {
    with_fixture(None, async |mut fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.seed_entries(scope_id(1), 2).await;
        let (store, repository) = (fixture.store().clone(), fixture.repository);
        let late = entry_key(repository, scope_id(1), Context::from([5u8; 16]));
        let listings = Arc::new(AtomicUsize::new(0));
        let counted = listings.clone();
        fixture.arm(Fault::listing(
            Some(std::time::Duration::from_millis(1)),
            Box::new(move |listed| {
                counted.fetch_add(1, Ordering::Relaxed);
                let store = store.clone();
                Box::pin(async move {
                    if listed == 1 {
                        let seed = Seed {
                            key: late,
                            file: Context::from([5u8; 16]),
                            latest: latest(None),
                        };
                        store
                            .set_if_absent(repository, scope_id(1), &[seed])
                            .await
                            .unwrap();
                    }
                })
            }),
        ));
        fixture.purge(scope_id(1)).await.unwrap();
        assert_eq!(listings.load(Ordering::Relaxed), 2);
        assert_eq!(fixture.entries(scope_id(1)).await, 0);
    })
    .await;
}

/// While a purge clears its scope's entries, a restore of an archived branch that keeps the scope,
/// and a branch off it, are refused with `FAILED_PRECONDITION`, and the purge completes.
#[tokio::test]
async fn a_scope_being_purged_refuses_a_restore_into_it_and_a_branch_off_an_archived_branch() {
    with_fixture(None, async |mut fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.seed_entries(scope_id(1), 1).await;
        let archived = fixture.branch_in(scope_id(1), "release-line").await;
        fixture.archive_branch(archived).await;
        let (reached, mut reaches) = tokio::sync::mpsc::unbounded_channel();
        let resume = Arc::new(tokio::sync::Notify::new());
        let held = resume.clone();
        fixture.arm(Fault::BeforeClear(Box::new(move || {
            reached.send(()).unwrap();
            let held = held.clone();
            Box::pin(async move { held.notified().await })
        })));
        let fixture = &fixture;
        let creates = async {
            reaches.recv().await.expect("the purge clears");
            let child = BranchId::from(uuid::Uuid::now_v7());
            let created = fixture.create_on(child, archived, "child").await;
            let restored = fixture.create_on(archived, archived, "release-line").await;
            resume.notify_one();
            (restored, created)
        };
        let (purged, (restored, created)) = tokio::join!(fixture.purge(scope_id(1)), creates);
        assert_eq!(code(restored), Code::FailedPrecondition);
        assert_eq!(code(created), Code::FailedPrecondition);
        purged.unwrap();
    })
    .await;
}

/// Runs a purge of scope 1, which holds an entry for each of `files`, while its first batch is in
/// its clear call, another server's purge of the scope runs to its end, and, where `create_again`
/// says, a create makes the scope again under its ID with an entry for each of `files`. Answers the
/// first purge's outcome.
async fn purge_raced_by_another(
    fixture: &mut Fixture,
    files: &[Context],
    create_again: bool,
) -> Result<(), Status> {
    let (reached, mut reaches) = tokio::sync::mpsc::unbounded_channel();
    let resume = Arc::new(tokio::sync::Notify::new());
    let held = resume.clone();
    let first = AtomicBool::new(true);
    fixture.arm(Fault::BeforeClear(Box::new(move || {
        if !first.swap(false, Ordering::Relaxed) {
            return Box::pin(async {});
        }
        reached.send(()).unwrap();
        let held = held.clone();
        Box::pin(async move { held.notified().await })
    })));
    let fixture = &*fixture;
    let other = async {
        reaches.recv().await.expect("the first purge clears");
        fixture.purge_on_another_server(scope_id(1)).await.unwrap();
        if create_again {
            fixture.create(1, "release").await.unwrap();
            fixture.seed_files(scope_id(1), files).await;
        }
        resume.notify_one();
    };
    tokio::join!(fixture.purge(scope_id(1)), other).0
}

/// Runs a purge of scope 1, live with no entries, in which, once its mark has swapped the scope's
/// metadata, another purge marks and removes the scope, and a create makes it again under its ID
/// and archives it. Answers the first purge's outcome.
async fn purge_whose_scope_is_created_again_after_its_mark(
    fixture: &mut Fixture,
) -> Result<(), Status> {
    let context = fixture.context();
    let (key, _) = branch::mutable_key(
        context.salt(),
        scope::METADATA,
        fixture.repository,
        scope_id(1),
    );
    let (immutable_store, repository) = (fixture.immutable_store.clone(), fixture.repository);
    let swaps = AtomicUsize::new(0);
    fixture.mutable_store = HookedStore::wrap(
        fixture.mutable_store.clone(),
        |_, _, _| Ok(()),
        Some(Box::new(move |inner, _, call, called, _| {
            let marked = matches!(call, StoreCall::CompareAndSwap)
                && called == key
                && swaps.fetch_add(1, Ordering::Relaxed) == 1;
            let context = Arc::new(RepositoryContext::new_server_context(
                immutable_store.clone(),
                inner,
                repository,
                allow_all_repositories(),
            ));
            Box::pin(async move {
                if marked {
                    let other = scope::mark_purging(context.clone(), scope_id(1))
                        .await
                        .unwrap()
                        .unwrap();
                    scope::remove(context.clone(), scope_id(1), other)
                        .await
                        .unwrap()
                        .unwrap();
                    scope::create(context.clone(), scope_id(1), "release", OTHER_USER, 7)
                        .await
                        .unwrap()
                        .unwrap();
                    scope::archive(context, scope_id(1)).await.unwrap().unwrap();
                }
                Ok(())
            })
        })),
    );
    fixture.purge(scope_id(1)).await
}

/// A purge whose scope another purge removes after its mark, and a create makes again under its ID
/// and archives, refuses at its removal with `FAILED_PRECONDITION`, and leaves the new scope's
/// record and name.
#[tokio::test]
async fn a_purge_whose_scope_is_created_again_after_its_mark_leaves_the_new_scope() {
    with_fixture(None, async |mut fixture| {
        fixture.create(1, "release").await.unwrap();
        assert_eq!(
            code(purge_whose_scope_is_created_again_after_its_mark(&mut fixture).await),
            Code::FailedPrecondition
        );
        assert_eq!(
            fixture.archived_record(scope_id(1)).await,
            (OTHER_USER.to_string(), "release".to_string())
        );
    })
    .await;
}

/// Without a causal lock store, a purge marks the scope, so one whose scope another purge removes
/// after its mark, and a create makes again under its ID and archives, refuses at its removal with
/// `FAILED_PRECONDITION`, and leaves the new scope's record and name.
#[tokio::test]
async fn without_a_causal_lock_store_a_purge_leaves_a_scope_created_again_after_its_mark() {
    with_fixture(None, async |mut fixture| {
        fixture.causal_lock_store = None;
        fixture.create(1, "release").await.unwrap();
        assert_eq!(
            code(purge_whose_scope_is_created_again_after_its_mark(&mut fixture).await),
            Code::FailedPrecondition
        );
        assert_eq!(
            fixture.archived_record(scope_id(1)).await,
            (OTHER_USER.to_string(), "release".to_string())
        );
    })
    .await;
}

/// A purge whose scope another purge removes while it clears, and a create makes again under its ID
/// with entries of the same files, stops with `FAILED_PRECONDITION` before its next batch: only the
/// batch in its clear call then clears the new scope's entries.
#[tokio::test]
async fn a_purge_whose_scope_is_created_again_while_it_clears_stops_before_its_next_batch() {
    with_fixture(None, async |mut fixture| {
        fixture.create(1, "release").await.unwrap();
        let files: Vec<Context> = (0..=scope_purge::CLEAR_BATCH)
            .map(|_| Context::from(uuid::Uuid::new_v4()))
            .collect();
        fixture.seed_files(scope_id(1), &files).await;
        assert_eq!(
            code(purge_raced_by_another(&mut fixture, &files, true).await),
            Code::FailedPrecondition
        );
        assert_eq!(fixture.entries(scope_id(1)).await, 1);
        assert!(!fixture.is_archived(scope_id(1)).await);
    })
    .await;
}

/// A purge whose scope another purge removes while it clears stops with `NOT_FOUND` before its next
/// batch.
#[tokio::test]
async fn a_purge_whose_scope_is_removed_while_it_clears_stops_before_its_next_batch() {
    with_fixture(None, async |mut fixture| {
        fixture.create(1, "release").await.unwrap();
        let files: Vec<Context> = (0..=scope_purge::CLEAR_BATCH)
            .map(|_| Context::from(uuid::Uuid::new_v4()))
            .collect();
        fixture.seed_files(scope_id(1), &files).await;
        assert_eq!(
            code(purge_raced_by_another(&mut fixture, &files, false).await),
            Code::NotFound
        );
        assert!(
            scope::get(fixture.context(), scope_id(1))
                .await
                .unwrap()
                .is_none()
        );
    })
    .await;
}

/// A get whose request is cancelled while it counts the live latest entries fails with `CANCELLED`
/// at its next check, once it has counted the rest of a [`scope_get::COUNT_BATCH`].
#[tokio::test]
async fn a_get_cancelled_while_it_counts_stops_at_its_next_batch() {
    with_fixture(None, async |mut fixture| {
        fixture.create(1, "release").await.unwrap();
        let batch = usize::try_from(scope_get::COUNT_BATCH).unwrap();
        fixture.seed_entries(scope_id(1), batch * 2).await;
        let cancellation = Cancellation::new();
        let cancel = cancellation.clone();
        let streamed = Arc::new(AtomicUsize::new(0));
        let counter = streamed.clone();
        fixture.arm(Fault::OnEntry(Arc::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
            cancel.cancel();
        })));
        let counted = with_request_cancellation(
            cancellation,
            fixture.get_counted(Query::Id(scope_id(1).into())),
        )
        .await;
        assert_eq!(code(counted), Code::Cancelled);
        assert_eq!(streamed.load(Ordering::Relaxed), batch);
    })
    .await;
}

/// A get asking for the live latest count by a request that is cancelled fails with `CANCELLED`
/// rather than count the scope's entries.
#[tokio::test]
async fn a_cancelled_get_does_not_count_the_live_latest_entries() {
    with_fixture(None, async |fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.seed_entries(scope_id(1), 3).await;
        let cancellation = Cancellation::new();
        cancellation.cancel();
        let counted = with_request_cancellation(
            cancellation,
            fixture.get_counted(Query::Id(scope_id(1).into())),
        )
        .await;
        assert_eq!(code(counted), Code::Cancelled);
    })
    .await;
}

/// Each scope verb that writes sends exactly one `scope_changed` notification naming the scope and
/// its verb: a create, a rename, an archive, a create that restores the archived scope, and a
/// purge.
#[tokio::test]
async fn each_scope_verb_notifies_its_change_once() {
    with_fixture(None, async |fixture| {
        let id = scope_id(1);
        fixture.create(1, "release").await.unwrap();
        assert_eq!(
            fixture.notified().await,
            [(id, notification::ScopeVerb::Create)]
        );
        fixture.rename(id, "release-2").await.unwrap();
        assert_eq!(
            fixture.notified().await,
            [(id, notification::ScopeVerb::Rename)]
        );
        fixture.archive(id).await.unwrap();
        assert_eq!(
            fixture.notified().await,
            [(id, notification::ScopeVerb::Archive)]
        );
        fixture.create(1, "release").await.unwrap();
        assert_eq!(
            fixture.notified().await,
            [(id, notification::ScopeVerb::Restore)]
        );
        fixture.purge(id).await.unwrap();
        assert_eq!(
            fixture.notified().await,
            [(id, notification::ScopeVerb::Purge)]
        );
    })
    .await;
}

/// A scope verb that is refused or fails sends no `scope_changed` notification: a rename of an
/// archived scope, an archive of an unknown one, a purge of the default scope, a create under a
/// taken name, and a purge a live branch refuses once the scope is archived. A purge that a live
/// branch refuses after archiving the live scope notifies that archive alone, as it counts it.
#[tokio::test]
async fn a_refused_or_failed_scope_verb_notifies_nothing() {
    with_fixture(None, async |fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.create(2, "retired").await.unwrap();
        fixture.archive(scope_id(2)).await.unwrap();
        fixture.notified().await;

        assert_eq!(
            code(fixture.rename(scope_id(2), "renamed").await),
            Code::FailedPrecondition
        );
        assert_eq!(code(fixture.archive(scope_id(9)).await), Code::NotFound);
        assert_eq!(
            code(
                fixture
                    .purge(scope::default_scope_id(fixture.repository))
                    .await
            ),
            Code::FailedPrecondition
        );
        assert_eq!(
            code(fixture.create(3, "release").await),
            Code::AlreadyExists
        );
        assert_eq!(fixture.notified().await, []);

        fixture.branch_in(scope_id(1), "release-line").await;
        assert_eq!(
            code(fixture.purge(scope_id(1)).await),
            Code::FailedPrecondition
        );
        assert_eq!(
            fixture.notified().await,
            [(scope_id(1), notification::ScopeVerb::Archive)]
        );
        assert_eq!(
            code(fixture.purge(scope_id(1)).await),
            Code::FailedPrecondition
        );
        assert_eq!(fixture.notified().await, []);
    })
    .await;
}

/// A purge joined while one of the same scope runs awaits the running purge and shares its outcome,
/// starting none of its own, and a purge joined once the running one has ended starts its own.
#[tokio::test]
async fn a_purge_joined_while_one_runs_shares_its_outcome() {
    let purges = Arc::new(PurgesInFlight::default());
    let key = (random::<RepositoryId>(), scope_id(1));
    let (finish, finished) = tokio::sync::oneshot::channel::<()>();
    let first = purges
        .join(key, |in_flight| async move {
            finished.await.expect("the test ends the purge");
            drop(in_flight);
            Err(Status::not_found("removed"))
        })
        .expect("the purge starts");
    let second = purges
        .join(key, |_| -> std::future::Ready<Result<(), Status>> {
            panic!("a second purge of the scope starts")
        })
        .expect("the purge joins the running one");
    finish.send(()).expect("the purge awaits the test");
    let (first, second) = tokio::join!(first, second);
    assert_eq!(
        (code(first), code(second)),
        (Code::NotFound, Code::NotFound)
    );

    purges
        .join(key, |in_flight| async move {
            drop(in_flight);
            Ok(())
        })
        .expect("the purge starts")
        .await
        .expect("the later purge succeeds");
}

/// A purge whose task drops its entry at once, as a spawn on a runtime that is shutting down does,
/// removes its entry while the join runs, answers what its task's join answers to the requests
/// awaiting it, and leaves the next purge of the scope free to start.
#[tokio::test]
async fn a_purge_dropped_as_it_starts_frees_its_scope() {
    let purges = Arc::new(PurgesInFlight::default());
    let key = (random::<RepositoryId>(), scope_id(1));
    let dropped = purges
        .join(key, |in_flight| {
            drop(in_flight);
            std::future::ready(Err(Status::internal("the task was dropped")))
        })
        .expect("the purge starts");
    assert_eq!(purges.awaiting(key), 0);
    assert_eq!(code(dropped.await), Code::Internal);
    purges
        .join(key, |in_flight| async move {
            drop(in_flight);
            Ok(())
        })
        .expect("the purge starts")
        .await
        .expect("the next purge starts");
}

/// A running purge of [`fill_purges`]: its key, the sender that ends it, and its outcome.
type Filling = (
    (RepositoryId, ScopeId),
    tokio::sync::oneshot::Sender<()>,
    PurgeOutcome,
);

/// Fills `purges` with [`PURGES_AT_ONCE`] purges of distinct scopes, each running in a task of its
/// own and holding its entry until its sender sends or is dropped.
fn fill_purges(purges: &Arc<PurgesInFlight>) -> Vec<Filling> {
    (0..PURGES_AT_ONCE)
        .map(|_| {
            let key = (random::<RepositoryId>(), scope_id(1));
            let (finish, finished) = tokio::sync::oneshot::channel::<()>();
            let outcome = purges
                .join(key, |in_flight| {
                    let task = lore_base::lore_spawn!(async move {
                        drop(finished.await);
                        drop(in_flight);
                        Ok(())
                    });
                    async move { task.await.expect("the purge's task runs") }
                })
                .expect("a purge within the limit starts");
            (key, finish, outcome)
        })
        .collect()
}

/// The refusal of a purge of a scope no purge runs, which must start no purge.
fn refused_join(purges: &Arc<PurgesInFlight>) -> Status {
    purges
        .join(
            (random::<RepositoryId>(), scope_id(1)),
            |_| -> std::future::Ready<Result<(), Status>> {
                panic!("a purge past the limit starts")
            },
        )
        .expect_err("a purge past the limit is refused")
}

/// A purge of a scope while [`PURGES_AT_ONCE`] purges of other scopes run on the server is refused
/// with `RESOURCE_EXHAUSTED` and writes nothing: its scope stays live with its entries.
#[tokio::test]
async fn a_purge_past_the_limit_is_refused_and_leaves_its_scope_untouched() {
    with_fixture(None, async |fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.seed_entries(scope_id(1), 2).await;
        let running = fill_purges(&fixture.purges);
        assert_eq!(
            code(fixture.purge(scope_id(1)).await),
            Code::ResourceExhausted
        );
        assert!(!fixture.is_archived(scope_id(1)).await);
        assert_eq!(fixture.entries(scope_id(1)).await, 2);
        drop(running);
    })
    .await;
}

/// A purge whose request ended first keeps its place among the purges the server runs until its
/// last write ends, and frees it then.
#[tokio::test]
async fn a_purge_whose_request_ends_first_keeps_its_place() {
    let purges = Arc::new(PurgesInFlight::default());
    let mut finishes = Vec::new();
    for (_, finish, outcome) in fill_purges(&purges) {
        drop(outcome);
        finishes.push(finish);
    }
    assert_eq!(refused_join(&purges).code(), Code::ResourceExhausted);
    finishes.pop().expect("a running purge").send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let started = purges.join((random::<RepositoryId>(), scope_id(1)), |in_flight| {
                drop(in_flight);
                std::future::ready(Ok(()))
            });
            if started.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the ended purge frees its place");
}

/// A purge of a scope whose purge runs joins it while [`PURGES_AT_ONCE`] purges run, and answers
/// its outcome.
#[tokio::test]
async fn a_purge_joins_a_running_one_at_the_limit() {
    let purges = Arc::new(PurgesInFlight::default());
    let mut running = fill_purges(&purges);
    assert_eq!(refused_join(&purges).code(), Code::ResourceExhausted);
    let (key, finish, _) = running.pop().expect("a running purge");
    let joined = purges
        .join(key, |_| -> std::future::Ready<Result<(), Status>> {
            panic!("a second purge of the scope starts")
        })
        .expect("a join is served at the limit");
    finish.send(()).unwrap();
    joined.await.expect("the join answers the purge's outcome");
}

/// A purge that has ended frees its place, so a purge of another scope starts.
#[tokio::test]
async fn a_finished_purge_frees_its_place() {
    let purges = Arc::new(PurgesInFlight::default());
    let mut running = fill_purges(&purges);
    assert_eq!(refused_join(&purges).code(), Code::ResourceExhausted);
    let (_, finish, outcome) = running.pop().expect("a running purge");
    finish.send(()).unwrap();
    outcome.await.expect("the purge succeeds");
    purges
        .join(
            (random::<RepositoryId>(), scope_id(1)),
            |in_flight| async move {
                drop(in_flight);
                Ok(())
            },
        )
        .expect("a purge starts in the freed place")
        .await
        .expect("the purge succeeds");
}

/// Pauses the notification of the first purge it is asked to send until `resume` is notified,
/// notifying `reached` as it starts waiting; sends every other scope notification at once.
struct PausedPurgeNotice {
    paused: AtomicBool,
    reached: Arc<tokio::sync::Notify>,
    resume: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl NotificationSender for PausedPurgeNotice {
    async fn branch_created(&self, _: RepositoryId, _: BranchId) {}

    async fn branch_pushed(&self, _: RepositoryId, _: BranchId, _: &str, _: Hash, _: u64) {}

    async fn branch_deleted(&self, _: RepositoryId, _: BranchId) {}

    async fn resource_locked(
        &self,
        _: RepositoryId,
        _: BranchId,
        _: &str,
        _: &[lore_base::types::LockResource],
    ) {
    }

    async fn resource_unlocked(
        &self,
        _: RepositoryId,
        _: BranchId,
        _: &str,
        _: &[lore_base::types::LockResource],
    ) {
    }

    async fn obliterate(
        &self,
        _: RepositoryId,
        _: lore_base::types::Address,
    ) -> Result<(), lore_revision::notification::NotificationError> {
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn compliance_check(
        &self,
        _: &str,
        _: RepositoryId,
        _: BranchId,
        _: &str,
        _: Hash,
        _: u64,
        _: Option<String>,
    ) {
    }

    async fn scope_changed(&self, _: RepositoryId, _: ScopeId, verb: scope::ScopeVerb) {
        if verb == scope::ScopeVerb::Purge && !self.paused.swap(true, Ordering::Relaxed) {
            self.reached.notify_one();
            self.resume.notified().await;
        }
    }
}

/// A purge frees its scope among the purges running on this server once it has removed the
/// scope, before its notification is sent: a purge sent while that notification is under way, of
/// the scope created again under its ID, starts a purge of its own and removes the new scope,
/// while the first request still answers its own purge's outcome.
#[tokio::test]
async fn a_purge_sent_while_the_last_one_notifies_starts_its_own() {
    with_fixture(None, async |mut fixture| {
        let reached = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        fixture.notifications = Arc::new(PausedPurgeNotice {
            paused: AtomicBool::new(false),
            reached: reached.clone(),
            resume: resume.clone(),
        });
        fixture.create(1, "release").await.unwrap();
        let fixture = &fixture;
        let key = (fixture.repository, scope_id(1));
        let again = async {
            reached.notified().await;
            assert_eq!(fixture.purges.awaiting(key), 0);
            fixture.create(1, "again").await.unwrap();
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                fixture.purge(scope_id(1)),
            )
            .await
            .expect("the purge starts its own rather than awaiting the notifying one")
            .expect("the purge succeeds");
            assert_eq!(
                code(fixture.get(Query::Id(scope_id(1).into())).await),
                Code::NotFound
            );
            resume.notify_one();
        };
        let (first, ()) = tokio::join!(fixture.purge(scope_id(1)), again);
        first.expect("the first purge answers its own outcome");
    })
    .await;
}

/// A purge sent while one of the same scope runs awaits the running purge: the scope is listed
/// once, and both requests answer the purge's outcome. The first listing waits until the second
/// purge awaits the first.
#[tokio::test]
async fn a_purge_sent_again_while_one_runs_awaits_it() {
    with_fixture(None, async |mut fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.seed_entries(scope_id(1), 2).await;
        let listings = Arc::new(AtomicUsize::new(0));
        let counted = listings.clone();
        let resume = Arc::new(tokio::sync::Notify::new());
        let held = resume.clone();
        fixture.arm(Fault::listing(
            None,
            Box::new(move |listed| {
                counted.fetch_add(1, Ordering::Relaxed);
                let held = held.clone();
                Box::pin(async move {
                    if listed == 0 {
                        held.notified().await;
                    }
                })
            }),
        ));
        let fixture = &fixture;
        let key = (fixture.repository, scope_id(1));
        let again = async {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while fixture.purges.awaiting(key) == 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("the first purge runs");
            let release = async {
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    while fixture.purges.awaiting(key) < 2 {
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    }
                })
                .await
                .expect("the second purge awaits the first");
                resume.notify_one();
            };
            tokio::join!(fixture.purge(scope_id(1)), release).0
        };
        let (first, second) = tokio::join!(fixture.purge(scope_id(1)), again);
        first.expect("the purge succeeds");
        second.expect("the purge sent again answers its outcome");
        assert_eq!(listings.load(Ordering::Relaxed), 1);
        assert_eq!(fixture.entries(scope_id(1)).await, 0);
    })
    .await;
}

/// A purge that fails at its archive, as for a scope with no metadata, logs that it ended without
/// removing the scope, at INFO for that refusal.
#[tokio::test]
async fn a_purge_that_fails_at_its_archive_logs_its_outcome() {
    with_fixture(None, async |fixture| {
        let (logs, _guard) = CapturedLogs::start();
        assert_eq!(code(fixture.purge(scope_id(9)).await), Code::NotFound);
        let event = logs.event("Scope purge ended without removing the scope");
        assert_eq!(event["code"], "NotFound");
    })
    .await;
}

/// A purge that a live branch refuses logs once, at INFO, that it ended without removing the scope,
/// with the scope and the refusal's code.
#[tokio::test]
async fn a_purge_a_live_branch_refuses_logs_once_at_info_with_its_scope_and_code() {
    with_fixture(None, async |fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.branch_in(scope_id(1), "release-line").await;
        let (logs, _guard) = CapturedLogs::start();
        assert_eq!(
            code(fixture.purge(scope_id(1)).await),
            Code::FailedPrecondition
        );
        let event = logs.event("Scope purge ended without removing the scope");
        assert_eq!(event["scope"], scope_id(1).to_string());
        assert_eq!(event["code"], "FailedPrecondition");
    })
    .await;
}

/// A purge that fails on a store error logs one WARN line, the failure's own, which names the
/// scope through the request's span.
#[tokio::test]
async fn a_purge_that_fails_on_a_store_error_logs_one_warning_naming_the_scope() {
    with_fixture(None, async |mut fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.arm(Fault::ScopeEntries);
        let (logs, _guard) = CapturedLogs::start();
        assert_eq!(code(fixture.purge(scope_id(1)).await), Code::Internal);
        let warnings: Vec<_> = logs
            .lines()
            .into_iter()
            .filter(|line| line["level"] == "WARN")
            .collect();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].to_string().contains(&scope_id(1).to_string()),
            "{warnings:?}"
        );
    })
    .await;
}

/// A repeated create or archive that finds the scope already in the state it asks for answers as
/// the first does, and sends `scope_changed` with its verb again.
#[tokio::test]
async fn a_repeated_scope_verb_notifies_its_change_again() {
    with_fixture(None, async |fixture| {
        let id = scope_id(1);
        for _ in 0..2 {
            fixture.create(1, "release").await.unwrap();
            assert_eq!(
                fixture.notified().await,
                [(id, notification::ScopeVerb::Create)]
            );
        }
        for _ in 0..2 {
            fixture.archive(id).await.unwrap();
            assert_eq!(
                fixture.notified().await,
                [(id, notification::ScopeVerb::Archive)]
            );
        }
    })
    .await;
}
