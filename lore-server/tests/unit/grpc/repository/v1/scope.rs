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
use lore_revision::repository::RepositoryContext;
use lore_revision::runtime::Cancellation;
use lore_revision::scope;
use lore_revision::scope::Refused;
use lore_revision::scope::ScopeId;
use lore_revision::state::allow_all_repositories;
use lore_revision::test_util::BranchStep;
use lore_revision::test_util::step_branch_writes;
use lore_server::authnz::repository_authorizer::RepositoryAuthorizer;
use lore_server::grpc::get_write_token;
use lore_server::grpc::repository::v1::scope_archive;
use lore_server::grpc::repository::v1::scope_create;
use lore_server::grpc::repository::v1::scope_get;
use lore_server::grpc::repository::v1::scope_purge;
use lore_server::grpc::repository::v1::scope_rename;
use lore_server::grpc::revision;
use lore_server::hooks::HookDispatcher;
use lore_server::lock::causal::CausalStore;
use lore_server::lock::causal::LocalCausalLockStore;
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
            &TestInstrumentProvider,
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
        let request = self.request(ScopePurgeRequest { id: id.into() });
        scope_purge::handler(
            request,
            &self.authorizer,
            self.immutable_store.clone(),
            self.mutable_store.clone(),
            self.causal_lock_store.as_ref(),
            &self.recorder,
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

    /// How many lifecycle writes the purges counted, by verb.
    fn counted(&self) -> Vec<(String, u64)> {
        self.recorder.counter_by("test.scope.lifecycle", "verb")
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
        .expect("the branch is created");
        branch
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
            &TestInstrumentProvider,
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
            &TestInstrumentProvider,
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
    let fixture = Fixture {
        immutable_store,
        mutable_store,
        repository: random::<RepositoryId>(),
        authorizer: caller.map_or_else(allow_all, |(tier, _)| tier.authorizer()),
        caller,
        causal_lock_store: Some(CausalStore::Local(Arc::new(LocalCausalLockStore::new(
            Lease::default(),
            Clock::system(),
            CausalLockMetrics::new(&CausalLockInstrumentProvider),
        )))),
        recorder: Recorder::new(),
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
/// the archive it made.
#[tokio::test]
async fn a_scope_restored_during_its_purge_is_refused_as_live() {
    with_fixture(None, async |fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture.seed_entries(scope_id(1), 3).await;
        let (reached, mut steps) = tokio::sync::mpsc::unbounded_channel();
        let resume = Arc::new(tokio::sync::Notify::new());
        let purge = step_branch_writes(reached, resume.clone(), fixture.purge(scope_id(1)));
        let restore = async {
            let mut restored = false;
            while let Some(step) = steps.recv().await {
                if step == BranchStep::ArchivedMetadataRead && !restored {
                    scope::restore(fixture.context(), scope_id(1), "release")
                        .await
                        .expect("the restore succeeds")
                        .expect("the archived scope is restored");
                    restored = true;
                }
                resume.notify_one();
            }
            restored
        };
        let (purged, restored) = tokio::join!(purge, restore);
        assert!(restored, "the purge reached its mark");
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

/// A purge whose request is cancelled while it lists the live branches reads no branch's
/// metadata after the cancellation, and leaves the scope archived with its metadata, counting the
/// archive it made.
#[tokio::test]
async fn a_purge_cancelled_during_its_scan_stops_before_its_next_branch_read() {
    with_fixture(None, async |mut fixture| {
        fixture.create(1, "release").await.unwrap();
        for index in 0..4 {
            fixture
                .create_branch(&format!("default-{index}"), Vec::new(), None)
                .await;
        }
        let cancellation = Cancellation::new();
        let reads_after = Arc::new(AtomicUsize::new(0));
        let (cancel, reads) = (cancellation.clone(), reads_after.clone());
        fixture.mutable_store = HookedStore::wrap(
            fixture.mutable_store.clone(),
            move |call, _key, key_type| {
                match (call, key_type) {
                    (StoreCall::List, KeyType::BranchId) => cancel.cancel(),
                    (StoreCall::Load, KeyType::BranchMetadata) if cancel.is_cancelled() => {
                        reads.fetch_add(1, Ordering::Relaxed);
                    }
                    _ => {}
                }
                Ok(())
            },
            None,
        );
        assert_eq!(
            code(fixture.purge_cancelled_by(scope_id(1), cancellation).await),
            Code::Cancelled
        );
        assert_eq!(reads_after.load(Ordering::Relaxed), 0);
        assert!(fixture.is_archived(scope_id(1)).await);
        assert_eq!(fixture.counted(), [("archive".to_string(), 1)]);
    })
    .await;
}

/// A purge whose request is cancelled while it clears the entries stops before its next batch,
/// leaving the scope archived and marked as being purged, which refuses a restore, with its
/// metadata and the entries it hadn't cleared, and counting the archive it made. Purging it again
/// finishes it.
#[tokio::test]
async fn a_purge_cancelled_during_its_clear_stops_before_its_next_batch() {
    with_fixture(None, async |mut fixture| {
        fixture.create(1, "release").await.unwrap();
        fixture
            .seed_entries(scope_id(1), scope_purge::CLEAR_BATCH + 1)
            .await;
        let cancellation = Cancellation::new();
        let cancel = cancellation.clone();
        fixture.arm(Fault::BeforeClear(Box::new(move || {
            cancel.cancel();
            Box::pin(async {})
        })));
        assert_eq!(
            code(fixture.purge_cancelled_by(scope_id(1), cancellation).await),
            Code::Cancelled
        );
        assert_eq!(fixture.entries(scope_id(1)).await, 1);
        assert!(fixture.is_archived(scope_id(1)).await);
        assert_eq!(fixture.counted(), [("archive".to_string(), 1)]);
        assert_eq!(
            scope::restore(fixture.context(), scope_id(1), "release")
                .await
                .unwrap(),
            Err(Refused::Purging)
        );

        fixture.purge(scope_id(1)).await.unwrap();
        assert_eq!(fixture.entries(scope_id(1)).await, 0);
        assert!(
            scope::get(fixture.context(), scope_id(1))
                .await
                .unwrap()
                .is_none()
        );
    })
    .await;
}

/// Runs a purge of scope 1, which holds an entry for each of `files`, while its first batch is in
/// its clear call, another purge of the scope runs to its end, and, where `create_again` says, a
/// create makes the scope again under its ID with an entry for each of `files`. Answers the first
/// purge's outcome.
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
        fixture.purge(scope_id(1)).await.unwrap();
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
