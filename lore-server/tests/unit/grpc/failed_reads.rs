// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! What a call that looks a record up answers where the store fails the read, holds damaged
//! content, or doesn't hold what is read.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use lore_base::error::AddressNotFound;
use lore_base::error::Cancelled;
use lore_base::error::Disconnected;
use lore_base::error::Oversized;
use lore_base::error::SlowDown;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::BranchPoint;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_proto::lore::model::v1 as model_v1;
use lore_proto::lore::repository::v1 as repository_v1;
use lore_proto::lore::revision::v1 as revision_v1;
use lore_proto::lore::thin_client::v1 as thin_client_v1;
use lore_revision::branch;
use lore_revision::branch::DEFAULT_HISTORY_STEP_SIZE;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::metadata::METADATA_MAX_SIZE;
use lore_revision::metadata::Metadata;
use lore_revision::repository;
use lore_revision::repository::RepositoryContext;
use lore_revision::runtime::Cancellation;
use lore_revision::state::State;
use lore_server::auth::jwt::AuthorizationToken;
use lore_server::authnz::repository_authorizer::AllowAllRepositoryAuthorizer;
use lore_server::authnz::repository_authorizer::RepositoryAuthorizer;
use lore_server::authnz::repository_registry::RepositoryRegistry;
use lore_server::grpc::get_write_token;
use lore_server::grpc::handlers;
use lore_server::grpc::handlers::branch_push::PushHandler;
use lore_server::grpc::handlers::branch_push::PushReport;
use lore_server::grpc::read_repository_metadata;
use lore_server::grpc::repository::v1 as repository_handlers;
use lore_server::grpc::revision::v1 as revision_handlers;
use lore_server::grpc::server::RevisionListAcceleration;
use lore_server::grpc::thinclient::v1 as thin_client_handlers;
use lore_server::hooks::HookDispatcher;
use lore_server::util::core_hop::with_request_cancellation;
use lore_storage::ImmutableStore;
use lore_storage::MutableStore;
use lore_storage::StoreError;
use lore_storage::hash::hash_function_arg;
use lore_storage::test_util::HookedImmutableStore;
use lore_storage::test_util::ImmutableCall;
use lore_storage::test_util::ReadFault;
use lore_storage::test_util::accepting_unvalidated_puts;
use lore_telemetry::InstrumentProvider;
use lore_transport::grpc::REPOSITORY_ID_KEY;
use rand::random;
use tonic::Code;
use tonic::Request;
use tonic::Status;
use tonic::metadata::BinaryMetadataValue;
use zerocopy::IntoBytes;

use crate::authnz::repository_authorizer::RefusingAuthorizer;
use crate::notification::testing::MockNotificationSender;
use crate::store::test_support::FAILED_READS;
use crate::store::test_support::FailingLoadStore;
use crate::store::test_support::TestInstrumentProvider;
use crate::store::test_support::seed_metadata;
use crate::store::test_support::server_context;
use crate::store::test_support::test_store_create;
use crate::store::test_support::with_blob_fault;
use crate::util::test_support::PUSH_ANY;
use crate::util::test_support::allow_all_authorizer;

const REPOSITORY: &str = "the-repository";
const BRANCH: &str = "the-branch";

/// A repository with a branch of two revisions, one created off the first of them and one without a
/// revision, a merge revision of the two that no branch holds, and the stores that hold it.
struct Fixture {
    immutable_store: Arc<dyn ImmutableStore>,
    mutable_store: Arc<dyn MutableStore>,
    repository: RepositoryId,
    repository_metadata: Hash,
    branch: BranchId,
    branch_metadata: Hash,
    child_branch: BranchId,
    empty_branch: BranchId,
    empty_branch_metadata: Hash,
    first: Hash,
    second: Hash,
    merge: Hash,
    revision_metadata: Hash,
}

/// A read of the store.
#[derive(Clone, Copy, Debug)]
enum Read {
    /// The value of a mutable key.
    Key(Hash),
    /// The blob of a hash, in the repository's partition.
    Blob(Hash),
}

impl Fixture {
    async fn seed() -> Self {
        let (immutable_store, mutable_store, _execution) =
            test_store_create().await.expect("create stores");
        let id = random::<RepositoryId>();
        let repository = seed_metadata(
            immutable_store.clone(),
            mutable_store.clone(),
            id,
            REPOSITORY,
        )
        .await;
        repository::store_name_to_id(repository.clone(), REPOSITORY, id)
            .await
            .expect("bind the repository's name");

        let branch = create_branch(&repository, BRANCH, vec![]).await;
        let empty_branch = create_branch(&repository, "the-empty-branch", vec![]).await;
        let mut metadata = Metadata::new();
        metadata.set_branch(branch).expect("set the branch");
        let revision_metadata = metadata
            .serialize(repository.clone())
            .await
            .expect("serialize the revision metadata");
        let first = push_revision(&repository, branch, Hash::default(), 1, revision_metadata).await;
        let second = push_revision(&repository, branch, first, 2, revision_metadata).await;
        let merge = store_revision(&repository, [second, first], 3, revision_metadata).await;
        let branch_point = BranchPoint {
            branch,
            revision: first,
        };
        let child_branch = create_branch(&repository, "the-child-branch", vec![branch_point]).await;

        Self {
            immutable_store,
            mutable_store,
            repository: id,
            repository_metadata: repository::metadata_hash(repository.clone())
                .await
                .expect("the repository has metadata"),
            branch,
            branch_metadata: branch::metadata_hash(repository.clone(), branch)
                .await
                .expect("the branch has metadata"),
            empty_branch_metadata: branch::metadata_hash(repository, empty_branch)
                .await
                .expect("the empty branch has metadata"),
            child_branch,
            empty_branch,
            first,
            second,
            merge,
            revision_metadata,
        }
    }

    /// The stores, where every read of `read` answers as `fault` says. A key fails with an error that
    /// has a code of its own, and a blob with an internal one. `None` for a key that would read as
    /// damaged, which no key does.
    async fn failing(mut self, read: Read, fault: ReadFault) -> Option<Self> {
        match read {
            Read::Key(key) => {
                let error = match fault {
                    ReadFault::Failed => StoreError::from(Disconnected),
                    ReadFault::Throttled => StoreError::from(SlowDown),
                    ReadFault::Absent => StoreError::from(AddressNotFound::from(
                        lore_base::types::Address::zero_context_hash(key),
                    )),
                    ReadFault::Damaged => return None,
                };
                self.mutable_store = FailingLoadStore::for_key(self.mutable_store, key, error);
            }
            Read::Blob(hash) => {
                self.immutable_store =
                    with_blob_fault(&self.immutable_store, self.repository, hash, fault).await;
            }
        }
        Some(self)
    }

    fn context(&self) -> Arc<RepositoryContext> {
        server_context(
            self.immutable_store.clone(),
            self.mutable_store.clone(),
            self.repository,
        )
    }

    /// A request for the repository, from its creator.
    fn request<T>(&self, message: T) -> Request<T> {
        let mut request = Request::new(message);
        request.metadata_mut().insert_bin(
            REPOSITORY_ID_KEY,
            BinaryMetadataValue::from_bytes(self.repository.data()),
        );
        request.extensions_mut().insert(AuthorizationToken {
            identity: Some("alice".to_string()),
            ..Default::default()
        });
        request
    }

    /// The first revision of the branch, by its number.
    fn first_identifier(&self) -> model_v1::RevisionIdentifier {
        model_v1::RevisionIdentifier {
            branch_id: self.branch.into(),
            number: 1,
        }
    }
}

async fn create_branch(
    repository: &Arc<RepositoryContext>,
    name: &str,
    stack: Vec<BranchPoint>,
) -> BranchId {
    branch::create(
        repository.clone(),
        &get_write_token(),
        BranchId::from(uuid::Uuid::now_v7()),
        name,
        branch::default_category(),
        "alice",
        1,
        stack,
        false,
        false,
    )
    .await
    .expect("create the branch")
}

/// Stores the revision `number` with the parents `parents`, its own branch's and a merged one.
async fn store_revision(
    repository: &Arc<RepositoryContext>,
    parents: [Hash; 2],
    number: u64,
    metadata: Hash,
) -> Hash {
    let state = State::new();
    state.set_parent_self(parents[0]);
    state.set_parent_other(parents[1]);
    state.set_revision_number(number);
    state.set_metadata_hash(metadata);
    state
        .serialize(repository.clone(), &get_write_token())
        .await
        .expect("serialize the revision")
}

async fn push_revision(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    parent: Hash,
    number: u64,
    metadata: Hash,
) -> Hash {
    let parents = [parent, Hash::default()];
    let revision = store_revision(repository, parents, number, metadata).await;
    push(repository.clone(), branch, revision)
        .await
        .expect("push the revision");
    revision
}

async fn push(
    repository: Arc<RepositoryContext>,
    branch: BranchId,
    revision: Hash,
) -> Result<(), Status> {
    handlers::branch_push::push(
        repository,
        None,
        branch,
        revision,
        PUSH_ANY,
        false,
        false,
        DEFAULT_HISTORY_STEP_SIZE,
        RevisionListAcceleration::default(),
        &mut PushReport::new(
            PushHandler::Legacy,
            Default::default(),
            handlers::branch_push::DEFAULT_MAX_FRAGMENT_LOOKUPS_IN_FLIGHT,
        ),
    )
    .await
    .map(drop)
}

fn repository_name(_: &Fixture) -> Read {
    Read::Key(hash_function_arg(
        repository::SALT_LORE,
        repository::ID,
        REPOSITORY,
    ))
}

fn repository_pointer(fixture: &Fixture) -> Read {
    Read::Key(
        repository::mutable_key(
            repository::SALT_LORE,
            repository::METADATA,
            fixture.repository,
        )
        .0,
    )
}

fn repository_metadata(fixture: &Fixture) -> Read {
    Read::Blob(fixture.repository_metadata)
}

fn branch_name(_: &Fixture) -> Read {
    Read::Key(hash_function_arg(repository::SALT_LORE, branch::ID, BRANCH))
}

fn branch_key(fixture: &Fixture, function: &str, branch: BranchId) -> Read {
    Read::Key(branch::mutable_key(repository::SALT_LORE, function, fixture.repository, branch).0)
}

fn branch_pointer(fixture: &Fixture) -> Read {
    branch_key(fixture, branch::METADATA, fixture.branch)
}

fn branch_metadata(fixture: &Fixture) -> Read {
    Read::Blob(fixture.branch_metadata)
}

fn branch_latest(fixture: &Fixture) -> Read {
    branch_key(fixture, branch::LATEST, fixture.branch)
}

fn first_revision(fixture: &Fixture) -> Read {
    Read::Blob(fixture.first)
}

fn second_revision(fixture: &Fixture) -> Read {
    Read::Blob(fixture.second)
}

fn revision_metadata(fixture: &Fixture) -> Read {
    Read::Blob(fixture.revision_metadata)
}

/// Checks what `call` answers where a store fails one of the reads it makes: the code
/// [`FAILED_READS`] gives a read that fails or finds damaged content, and what `reads` gives
/// beside the read where the store doesn't hold what is read. Each case has stores of its own.
///
/// A caller pauses the clock, so that a throttled read's back-off passes at once.
async fn check<T, F: Future<Output = Result<T, Status>>>(
    reads: impl IntoIterator<Item = (fn(&Fixture) -> Read, Result<(), Code>)>,
    call: impl Fn(Fixture) -> F,
) {
    LORE_CONTEXT
        .scope(crate::util::test_support::setup_test_execution(), async {
            for (read, absent) in reads {
                let faults = FAILED_READS
                    .map(|(fault, code)| (fault, Err(code)))
                    .into_iter()
                    .chain([(ReadFault::Absent, absent)]);
                for (fault, expected) in faults {
                    let fixture = Box::pin(Fixture::seed()).await;
                    let read = read(&fixture);
                    let Some(fixture) = fixture.failing(read, fault).await else {
                        continue;
                    };
                    let answer = Box::pin(call(fixture)).await;
                    assert_eq!(
                        answer.map(drop).map_err(|status| status.code()),
                        expected,
                        "{read:?} {fault:?}"
                    );
                }
            }
        })
        .await;
}

const NOT_FOUND: Result<(), Code> = Err(Code::NotFound);
const INVALID_ARGUMENT: Result<(), Code> = Err(Code::InvalidArgument);

#[tokio::test(start_paused = true)]
async fn a_legacy_branch_query_by_name() {
    use lore_proto::branch_query_request::Query;
    check(
        [
            (branch_name as fn(&Fixture) -> Read, NOT_FOUND),
            (branch_pointer, NOT_FOUND),
            (branch_metadata, NOT_FOUND),
            (branch_latest, Ok(())),
        ],
        |fixture| {
            handlers::branch_query::handler(
                fixture.request(lore_proto::BranchQueryRequest {
                    query: Some(Query::Name(BRANCH.to_string())),
                }),
                fixture.immutable_store,
                fixture.mutable_store,
            )
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_legacy_branch_query_by_id() {
    use lore_proto::branch_query_request::Query;
    check(
        [
            (branch_pointer as fn(&Fixture) -> Read, NOT_FOUND),
            (branch_metadata, NOT_FOUND),
            (branch_latest, Ok(())),
            (branch_name, Ok(())),
        ],
        |fixture| {
            handlers::branch_query::handler(
                fixture.request(lore_proto::BranchQueryRequest {
                    query: Some(Query::Id(fixture.branch.into())),
                }),
                fixture.immutable_store,
                fixture.mutable_store,
            )
        },
    )
    .await;
}

/// A query by ID says that a branch is live where its name maps to it, and names its latest revision,
/// zero for none.
#[tokio::test]
async fn a_legacy_branch_query_by_id_says_whether_the_branch_is_live() {
    use lore_proto::branch_query_request::Query;
    LORE_CONTEXT
        .scope(crate::util::test_support::setup_test_execution(), async {
            for (absent, deleted, has_latest) in [
                (None, false, true),
                (Some(branch_name as fn(&Fixture) -> Read), true, true),
                (Some(branch_latest), false, false),
            ] {
                let mut fixture = Box::pin(Fixture::seed()).await;
                let latest = if has_latest {
                    fixture.second
                } else {
                    Hash::default()
                };
                let read = absent.map(|absent| absent(&fixture));
                if let Some(read) = read {
                    fixture = fixture
                        .failing(read, ReadFault::Absent)
                        .await
                        .expect("a key can be absent");
                }

                let answer = handlers::branch_query::handler(
                    fixture.request(lore_proto::BranchQueryRequest {
                        query: Some(Query::Id(fixture.branch.into())),
                    }),
                    fixture.immutable_store,
                    fixture.mutable_store,
                )
                .await
                .expect("the branch has metadata")
                .into_inner();

                assert_eq!(
                    (answer.deleted, Hash::from(answer.revision.as_ref())),
                    (deleted, latest),
                    "without {read:?}"
                );
            }
        })
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_legacy_branch_get() {
    check(
        [
            (branch_pointer as fn(&Fixture) -> Read, NOT_FOUND),
            (branch_metadata, NOT_FOUND),
            (branch_latest, Ok(())),
        ],
        |fixture| {
            handlers::branch_get::handler(
                fixture.request(lore_proto::BranchGetRequest {
                    branch: fixture.branch.into(),
                }),
                fixture.immutable_store,
                fixture.mutable_store,
            )
        },
    )
    .await;
}

/// The branch is the source of one diff and the target of the other, against its child branch.
#[tokio::test(start_paused = true)]
async fn a_legacy_branch_diff() {
    for from_child in [false, true] {
        check(
            [
                (branch_pointer as fn(&Fixture) -> Read, NOT_FOUND),
                (branch_metadata, NOT_FOUND),
                (branch_latest, Ok(())),
            ],
            |fixture| {
                let (source, target) = if from_child {
                    (fixture.child_branch, fixture.branch)
                } else {
                    (fixture.branch, fixture.child_branch)
                };
                handlers::branch_diff::handler(
                    fixture.request(lore_proto::BranchDiffRequest {
                        branch_source: source.into(),
                        branch_target: target.into(),
                        revision_source: Some(fixture.first.into()),
                        revision_target: Some(fixture.first.into()),
                        autoresolve: false,
                    }),
                    fixture.immutable_store,
                    fixture.mutable_store,
                    allow_all_authorizer(),
                )
            },
        )
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_legacy_branch_metadata_get() {
    check(
        [(branch_pointer as fn(&Fixture) -> Read, NOT_FOUND)],
        |fixture| {
            handlers::branch_metadata_get::handler(
                fixture.request(lore_proto::BranchMetadataGetRequest {
                    branch_id: fixture.branch.into(),
                }),
                fixture.immutable_store,
                fixture.mutable_store,
            )
        },
    )
    .await;
}

/// A push to a branch that has no latest revision takes its own as the first. One that can't read
/// the latest revision doesn't. A branch whose metadata content is missing exists, so a push to it
/// doesn't answer that it doesn't, for which a client creates the branch.
#[tokio::test(start_paused = true)]
async fn a_push() {
    fn empty_pointer(fixture: &Fixture) -> Read {
        branch_key(fixture, branch::METADATA, fixture.empty_branch)
    }
    fn empty_metadata(fixture: &Fixture) -> Read {
        Read::Blob(fixture.empty_branch_metadata)
    }
    fn empty_latest(fixture: &Fixture) -> Read {
        branch_key(fixture, branch::LATEST, fixture.empty_branch)
    }
    check(
        [
            (empty_pointer as fn(&Fixture) -> Read, NOT_FOUND),
            (empty_metadata, Err(Code::Internal)),
            (empty_latest, Ok(())),
        ],
        |fixture| push(fixture.context(), fixture.empty_branch, fixture.first),
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_legacy_repository_query_by_name() {
    use lore_proto::repository_query_request::Query;
    check(
        [
            (repository_name as fn(&Fixture) -> Read, NOT_FOUND),
            (repository_pointer, NOT_FOUND),
            (repository_metadata, NOT_FOUND),
        ],
        |fixture| {
            handlers::repository_query::handler(
                fixture.request(lore_proto::RepositoryQueryRequest {
                    query: Some(Query::Name(REPOSITORY.to_string())),
                }),
                Arc::new(AllowAllRepositoryAuthorizer),
                fixture.immutable_store,
                fixture.mutable_store,
            )
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_legacy_repository_query_by_id() {
    use lore_proto::repository_query_request::Query;
    check(
        [
            (repository_pointer as fn(&Fixture) -> Read, NOT_FOUND),
            (repository_metadata, NOT_FOUND),
            (repository_name, Ok(())),
        ],
        |fixture| {
            handlers::repository_query::handler(
                fixture.request(lore_proto::RepositoryQueryRequest {
                    query: Some(Query::Id(fixture.repository.into())),
                }),
                Arc::new(AllowAllRepositoryAuthorizer),
                fixture.immutable_store,
                fixture.mutable_store,
            )
        },
    )
    .await;
}

/// A caller the authorizer refuses is answered that the repository doesn't exist, by ID and by name in
/// both APIs, where the repository's records fail to read too: any other answer would tell the caller
/// that it exists.
#[tokio::test(start_paused = true)]
async fn a_refused_repository_lookup_answers_not_found_where_a_read_would_fail() {
    LORE_CONTEXT
        .scope(crate::util::test_support::setup_test_execution(), async {
            let faults = FAILED_READS.map(|(fault, _code)| fault);
            for read in [repository_pointer, repository_metadata] {
                for fault in faults.into_iter().chain([ReadFault::Absent]) {
                    let fixture = Box::pin(Fixture::seed()).await;
                    let read = read(&fixture);
                    let Some(fixture) = fixture.failing(read, fault).await else {
                        continue;
                    };
                    for by_name in [false, true] {
                        let refusing =
                            Arc::new(RefusingAuthorizer(Status::permission_denied("refused")));
                        assert_eq!(
                            Box::pin(repository_lookups(&fixture, refusing, by_name)).await,
                            [NOT_FOUND; 2],
                            "{read:?} {fault:?}, by name {by_name}"
                        );
                    }
                }
            }
        })
        .await;
}

/// A repository lookup whose caller went away while the repository was read gets no failure of the
/// server, by ID and by name in both APIs.
#[tokio::test]
async fn a_cancelled_repository_lookup_is_cancelled() {
    LORE_CONTEXT
        .scope(crate::util::test_support::setup_test_execution(), async {
            let mut fixture = Box::pin(Fixture::seed()).await;
            let Read::Key(pointer) = repository_pointer(&fixture) else {
                unreachable!("the metadata pointer is a key");
            };
            let cancelled = StoreError::from(Cancelled);
            fixture.mutable_store =
                FailingLoadStore::for_key(fixture.mutable_store, pointer, cancelled);
            for by_name in [false, true] {
                let permitting = Arc::new(AllowAllRepositoryAuthorizer);
                assert_eq!(
                    Box::pin(repository_lookups(&fixture, permitting, by_name)).await,
                    [Err(Code::Cancelled); 2],
                    "by name {by_name}"
                );
            }
        })
        .await;
}

/// What `RepositoryQuery` and `RepositoryGet` answer a caller `authorizer` decides on.
async fn repository_lookups(
    fixture: &Fixture,
    authorizer: Arc<dyn RepositoryAuthorizer>,
    by_name: bool,
) -> [Result<(), Code>; 2] {
    use lore_proto::repository_query_request::Query as LegacyQuery;
    use repository_v1::repository_get_request::Query;
    let (legacy_query, query) = if by_name {
        (
            LegacyQuery::Name(REPOSITORY.to_string()),
            Query::Name(REPOSITORY.to_string()),
        )
    } else {
        (
            LegacyQuery::Id(fixture.repository.into()),
            Query::Id(fixture.repository.into()),
        )
    };
    let queried = handlers::repository_query::handler(
        fixture.request(lore_proto::RepositoryQueryRequest {
            query: Some(legacy_query),
        }),
        authorizer.clone(),
        fixture.immutable_store.clone(),
        fixture.mutable_store.clone(),
    )
    .await
    .map(drop);
    let got = repository_handlers::repository_get::handler(
        fixture.request(repository_v1::RepositoryGetRequest { query: Some(query) }),
        authorizer,
        fixture.immutable_store.clone(),
        fixture.mutable_store.clone(),
        &None,
    )
    .await
    .map(drop);
    [queried, got].map(|answer| answer.map_err(|status| status.code()))
}

#[tokio::test(start_paused = true)]
async fn a_legacy_repository_delete() {
    check(
        [
            (repository_pointer as fn(&Fixture) -> Read, NOT_FOUND),
            (repository_metadata, NOT_FOUND),
            (repository_name, Ok(())),
        ],
        |fixture| async move {
            handlers::repository_delete::handler(
                fixture.request(lore_proto::RepositoryDeleteRequest {
                    id: Context::from(fixture.repository).into(),
                }),
                &RepositoryRegistry::Unregistered,
                &allow_all_authorizer(),
                fixture.immutable_store,
                fixture.mutable_store,
                &TestInstrumentProvider,
            )
            .await
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_legacy_repository_metadata_get() {
    check(
        [(repository_pointer as fn(&Fixture) -> Read, NOT_FOUND)],
        |fixture| {
            handlers::repository_metadata_get::handler(
                fixture.request(lore_proto::RepositoryMetadataGetRequest {
                    repository_id: fixture.repository.into(),
                }),
                Arc::new(AllowAllRepositoryAuthorizer),
                fixture.immutable_store,
                fixture.mutable_store,
            )
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_legacy_revision_describe() {
    check(
        [
            (second_revision as fn(&Fixture) -> Read, INVALID_ARGUMENT),
            (revision_metadata, INVALID_ARGUMENT),
            (first_revision, INVALID_ARGUMENT),
        ],
        |fixture| {
            handlers::revision_describe::handler(
                fixture.request(lore_proto::RevisionDescribeRequest {
                    id: fixture.second.into(),
                }),
                fixture.immutable_store,
                fixture.mutable_store,
            )
        },
    )
    .await;
}

/// The description of a merge reads the state of each parent.
#[tokio::test(start_paused = true)]
async fn a_legacy_revision_describe_of_a_merge() {
    check(
        [
            (second_revision as fn(&Fixture) -> Read, INVALID_ARGUMENT),
            (first_revision, INVALID_ARGUMENT),
        ],
        |fixture| {
            handlers::revision_describe::handler(
                fixture.request(lore_proto::RevisionDescribeRequest {
                    id: fixture.merge.into(),
                }),
                fixture.immutable_store,
                fixture.mutable_store,
            )
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_legacy_revision_diff() {
    check(
        [
            (first_revision as fn(&Fixture) -> Read, INVALID_ARGUMENT),
            (second_revision, INVALID_ARGUMENT),
        ],
        |fixture| {
            handlers::revision_diff::handler(
                fixture.request(lore_proto::RevisionDiffRequest {
                    revision_from: fixture.first.into(),
                    revision_to: fixture.second.into(),
                }),
                fixture.immutable_store,
                fixture.mutable_store,
                allow_all_authorizer(),
            )
        },
    )
    .await;
}

/// A caller that went away while a revision number is looked up gets no failure of the server.
#[tokio::test]
async fn a_cancelled_revision_list_by_number_is_cancelled() {
    use lore_proto::revision_list_request::Start;
    LORE_CONTEXT
        .scope(crate::util::test_support::setup_test_execution(), async {
            let fixture = Box::pin(Fixture::seed()).await;
            let start = Start::Identifier(lore_proto::RevisionIdentifer {
                branch: fixture.branch.into(),
                number: 1,
            });
            let cancellation = Cancellation::new();
            cancellation.cancel();

            let answer = Box::pin(with_request_cancellation(
                cancellation,
                legacy_revision_list(fixture, start),
            ))
            .await;

            assert_eq!(answer.map_err(|status| status.code()), Err(Code::Cancelled));
        })
        .await;
}

/// A revision in a format newer than this build reads isn't the caller's mistake.
#[tokio::test]
async fn a_revision_in_a_newer_format_is_an_internal_failure() {
    LORE_CONTEXT
        .scope(crate::util::test_support::setup_test_execution(), async {
            let fixture = Box::pin(Fixture::seed()).await;
            let context = fixture.context();
            let state = State::deserialize(context.clone(), fixture.first)
                .await
                .expect("read the revision");
            let mut newer = state.state_data().as_bytes().to_vec();
            let format = size_of::<u32>()..2 * size_of::<u32>();
            newer[format].fill(u8::MAX);
            let revision = lore_revision::immutable::write(
                context,
                Context::default(),
                Bytes::from(newer),
                lore_storage::WriteOptions::default(),
            )
            .await
            .expect("write the revision")
            .hash;

            let answer = handlers::revision_describe::handler(
                fixture.request(lore_proto::RevisionDescribeRequest {
                    id: revision.into(),
                }),
                fixture.immutable_store,
                fixture.mutable_store,
            )
            .await;

            assert_eq!(
                answer.map(drop).map_err(|status| status.code()),
                Err(Code::Internal)
            );
        })
        .await;
}

/// Content that reads whole and isn't a revision, smaller than one, of its size or larger, is the
/// caller's mistake where a request names it as one.
#[tokio::test]
async fn content_that_is_no_revision_is_an_invalid_argument() {
    LORE_CONTEXT
        .scope(crate::util::test_support::setup_test_execution(), async {
            let fixture = Box::pin(Fixture::seed()).await;
            for size in [
                12,
                size_of::<lore_revision::state::StateData>(),
                100_000,
                1_000_000,
            ] {
                let content = lore_revision::immutable::write(
                    fixture.context(),
                    Context::default(),
                    Bytes::from(vec![1; size]),
                    lore_storage::WriteOptions::default(),
                )
                .await
                .expect("write the content")
                .hash;
                let stores = || {
                    (
                        fixture.immutable_store.clone(),
                        fixture.mutable_store.clone(),
                    )
                };
                let (immutable_store, mutable_store) = stores();
                let described = handlers::revision_describe::handler(
                    fixture.request(lore_proto::RevisionDescribeRequest { id: content.into() }),
                    immutable_store,
                    mutable_store,
                )
                .await
                .map(drop);
                let mut answers = vec![described];
                for (from, to) in [(content, fixture.first), (fixture.first, content)] {
                    let (immutable_store, mutable_store) = stores();
                    let compared = Box::pin(handlers::revision_diff::handler(
                        fixture.request(lore_proto::RevisionDiffRequest {
                            revision_from: from.into(),
                            revision_to: to.into(),
                        }),
                        immutable_store,
                        mutable_store,
                        allow_all_authorizer(),
                    ))
                    .await
                    .map(drop);
                    answers.push(compared);
                }
                for answer in answers {
                    assert_eq!(
                        answer.map_err(|status| status.code()),
                        INVALID_ARGUMENT,
                        "{size} bytes"
                    );
                }
            }
        })
        .await;
}

/// Content that doesn't read as the revision or the metadata a request names is read a second time,
/// to tell whether the caller named something else. A second read that is throttled or cancelled
/// leaves that open, and answers so.
///
/// The clock is paused, so the back-off passes at once.
#[tokio::test(start_paused = true)]
async fn a_second_read_of_named_content_that_does_not_end_answers_why() {
    LORE_CONTEXT
        .scope(crate::util::test_support::setup_test_execution(), async {
            for named in [
                Named::Revision,
                Named::Metadata,
                Named::MetadataOfSeveralFragments,
            ] {
                for (failure, code) in [
                    (StoreError::from(SlowDown), Code::ResourceExhausted),
                    (StoreError::from(Cancelled), Code::Cancelled),
                    (
                        StoreError::internal("a read the test fails"),
                        Code::Internal,
                    ),
                ] {
                    let mut fixture = Box::pin(Fixture::seed()).await;
                    let words = if matches!(named, Named::MetadataOfSeveralFragments) {
                        75_000
                    } else {
                        80
                    };
                    let content = lore_revision::immutable::write(
                        fixture.context(),
                        Context::default(),
                        Bytes::from_iter((0..words).flat_map(u32::to_le_bytes)),
                        lore_storage::WriteOptions::default(),
                    )
                    .await
                    .expect("write the content")
                    .hash;
                    let failing = if matches!(named, Named::MetadataOfSeveralFragments) {
                        first_leaf(&fixture, content).await
                    } else {
                        content
                    };
                    let read_once = AtomicBool::new(false);
                    fixture.immutable_store = HookedImmutableStore::wrap(
                        fixture.immutable_store,
                        move |call, _partition, address| {
                            if call == ImmutableCall::Get
                                && address.hash == failing
                                && read_once.swap(true, Ordering::Relaxed)
                            {
                                return Err(failure.clone());
                            }
                            Ok(())
                        },
                    );

                    let answer = if matches!(named, Named::Revision) {
                        handlers::revision_describe::handler(
                            fixture.request(lore_proto::RevisionDescribeRequest {
                                id: content.into(),
                            }),
                            fixture.immutable_store,
                            fixture.mutable_store,
                        )
                        .await
                        .map(drop)
                    } else {
                        let set = MetadataSet::Branch;
                        Box::pin(set.call(fixture, Hash::default(), content)).await
                    };

                    assert_eq!(
                        answer.map_err(|status| status.code()),
                        Err(code),
                        "{named:?}"
                    );
                }
            }
        })
        .await;
}

/// What a request names content of another kind as.
#[derive(Clone, Copy, Debug)]
enum Named {
    Revision,
    Metadata,
    /// Metadata, where the content is stored as a fragment list and its first leaf fails.
    MetadataOfSeveralFragments,
}

/// The first leaf of the fragment list `named` names.
async fn first_leaf(fixture: &Fixture, named: Hash) -> Hash {
    let (root, list) = lore_revision::immutable::load_root(
        fixture.context(),
        lore_base::types::Address::zero_context_hash(named),
        lore_storage::ReadOptions::default(),
    )
    .await
    .expect("load the fragment list");
    assert_ne!(
        root.flags & lore_storage::FragmentFlags::PayloadFragmented,
        0,
        "the content is a fragment list"
    );
    Hash::from(&list[..size_of::<Hash>()])
}

/// A read of the content of a branch's metadata that a cancel stopped is no failure of the server.
#[tokio::test]
async fn a_cancelled_read_of_the_metadata_of_a_branch_is_cancelled() {
    use revision_v1::branch_get_request::Query;
    LORE_CONTEXT
        .scope(crate::util::test_support::setup_test_execution(), async {
            for query in [None, Some(false), Some(true)] {
                let mut fixture = Box::pin(Fixture::seed()).await;
                let metadata = fixture.branch_metadata;
                fixture.immutable_store = HookedImmutableStore::wrap(
                    fixture.immutable_store,
                    move |call, _partition, address| {
                        if call == ImmutableCall::Get && address.hash == metadata {
                            return Err(StoreError::from(Cancelled));
                        }
                        Ok(())
                    },
                );
                let answer = match query {
                    None => push(fixture.context(), fixture.branch, fixture.second).await,
                    Some(by_name) => {
                        let query = if by_name {
                            Query::Name(BRANCH.to_string())
                        } else {
                            Query::Id(fixture.branch.into())
                        };
                        revision_handlers::branch_get::handler(
                            fixture.request(revision_v1::BranchGetRequest { query: Some(query) }),
                            fixture.immutable_store,
                            fixture.mutable_store,
                            &None,
                        )
                        .await
                        .map(drop)
                    }
                };
                assert_eq!(
                    answer.map_err(|status| status.code()),
                    Err(Code::Cancelled),
                    "a push, or a get by name: {query:?}"
                );
            }
        })
        .await;
}

fn legacy_list_instruments() -> lore_server::grpc::revision_service::RevisionListInstruments {
    let provider = TestInstrumentProvider;
    lore_server::grpc::revision_service::RevisionListInstruments {
        resolve_start_duration: provider.latency_histogram_ms("test.resolve_start.duration"),
        relative_age_seconds: provider.length_histogram("test.relative_age_seconds", vec![1.0]),
        walk_duration: provider.latency_histogram_ms("test.walk.duration"),
    }
}

async fn legacy_revision_list(
    fixture: Fixture,
    start: lore_proto::revision_list_request::Start,
) -> Result<(), Status> {
    handlers::revision_list::handler(
        fixture.request(lore_proto::RevisionListRequest { start: Some(start) }),
        fixture.immutable_store,
        fixture.mutable_store,
        DEFAULT_HISTORY_STEP_SIZE,
        RevisionListAcceleration::default(),
        &legacy_list_instruments(),
    )
    .await
    .map(drop)
}

/// The number is found by a walk down from the latest revision, which reads the second.
#[tokio::test(start_paused = true)]
async fn a_legacy_revision_list_by_number() {
    use lore_proto::revision_list_request::Start;
    check(
        [
            (branch_latest as fn(&Fixture) -> Read, INVALID_ARGUMENT),
            (second_revision, INVALID_ARGUMENT),
        ],
        |fixture| {
            let start = Start::Identifier(lore_proto::RevisionIdentifer {
                branch: fixture.branch.into(),
                number: 1,
            });
            legacy_revision_list(fixture, start)
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_legacy_revision_list_by_signature() {
    use lore_proto::revision_list_request::Start;
    check(
        [(first_revision as fn(&Fixture) -> Read, NOT_FOUND)],
        |fixture| {
            let start = Start::Signature(fixture.first.into());
            legacy_revision_list(fixture, start)
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_legacy_revision_state_history() {
    check(
        [(second_revision as fn(&Fixture) -> Read, NOT_FOUND)],
        |fixture| {
            handlers::revision_state_history::handler(
                fixture.request(lore_proto::RevisionStateHistoryRequest {
                    revision: fixture.second.into(),
                    depth: 5,
                    follow_merge: false,
                    with_metadata: false,
                }),
                fixture.immutable_store,
                fixture.mutable_store,
            )
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn the_repository_metadata_a_permission_check_reads() {
    check(
        [
            (repository_pointer as fn(&Fixture) -> Read, NOT_FOUND),
            (repository_metadata, NOT_FOUND),
        ],
        |fixture| read_repository_metadata(fixture.context()),
    )
    .await;
}

/// The content of the branch's metadata, which the pointer names, is the server's own to hold, so
/// its absence is a failure.
#[tokio::test(start_paused = true)]
async fn a_branch_get() {
    use revision_v1::branch_get_request::Query;
    for by_name in [false, true] {
        check(
            [
                (
                    branch_name as fn(&Fixture) -> Read,
                    if by_name { NOT_FOUND } else { Ok(()) },
                ),
                (branch_pointer, NOT_FOUND),
                (branch_metadata, Err(Code::Internal)),
                (branch_latest, Ok(())),
            ],
            |fixture| async move {
                let query = if by_name {
                    Query::Name(BRANCH.to_string())
                } else {
                    Query::Id(fixture.branch.into())
                };
                revision_handlers::branch_get::handler(
                    fixture.request(revision_v1::BranchGetRequest { query: Some(query) }),
                    fixture.immutable_store,
                    fixture.mutable_store,
                    &None,
                )
                .await
            },
        )
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_branch_delete() {
    check(
        [
            (branch_pointer as fn(&Fixture) -> Read, NOT_FOUND),
            (branch_metadata, NOT_FOUND),
        ],
        |fixture| async move {
            revision_handlers::branch_delete::handler(
                fixture.request(revision_v1::BranchDeleteRequest {
                    id: fixture.branch.into(),
                }),
                &allow_all_authorizer(),
                fixture.immutable_store,
                fixture.mutable_store,
                Arc::new(MockNotificationSender::new()),
                None,
                &None,
                &Arc::new(HookDispatcher::empty()),
                &TestInstrumentProvider,
            )
            .await
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_repository_get() {
    use repository_v1::repository_get_request::Query;
    for by_name in [false, true] {
        check(
            [
                (
                    repository_name as fn(&Fixture) -> Read,
                    if by_name { NOT_FOUND } else { Ok(()) },
                ),
                (repository_pointer, NOT_FOUND),
                (repository_metadata, NOT_FOUND),
            ],
            |fixture| async move {
                let query = if by_name {
                    Query::Name(REPOSITORY.to_string())
                } else {
                    Query::Id(fixture.repository.into())
                };
                repository_handlers::repository_get::handler(
                    fixture.request(repository_v1::RepositoryGetRequest { query: Some(query) }),
                    Arc::new(AllowAllRepositoryAuthorizer),
                    fixture.immutable_store,
                    fixture.mutable_store,
                    &None,
                )
                .await
            },
        )
        .await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_repository_delete() {
    check(
        [
            (repository_pointer as fn(&Fixture) -> Read, NOT_FOUND),
            (repository_metadata, NOT_FOUND),
            (repository_name, Ok(())),
        ],
        |fixture| async move {
            repository_handlers::repository_delete::handler(
                fixture.request(repository_v1::RepositoryDeleteRequest {
                    id: Context::from(fixture.repository).into(),
                }),
                &RepositoryRegistry::Unregistered,
                &allow_all_authorizer(),
                fixture.immutable_store,
                fixture.mutable_store,
                &TestInstrumentProvider,
            )
            .await
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_repository_metadata_get() {
    check(
        [(repository_pointer as fn(&Fixture) -> Read, NOT_FOUND)],
        |fixture| {
            repository_handlers::repository_metadata_get::handler(
                fixture.request(repository_v1::RepositoryMetadataGetRequest {
                    id: fixture.repository.into(),
                }),
                Arc::new(AllowAllRepositoryAuthorizer),
                fixture.immutable_store,
                fixture.mutable_store,
            )
        },
    )
    .await;
}

async fn revision_list(
    fixture: Fixture,
    start: revision_v1::revision_list_request::Start,
) -> Result<(), Status> {
    let provider = TestInstrumentProvider;
    revision_handlers::revision_list::handler(
        fixture.request(revision_v1::RevisionListRequest { start: Some(start) }),
        fixture.immutable_store,
        fixture.mutable_store,
        DEFAULT_HISTORY_STEP_SIZE,
        RevisionListAcceleration::default(),
        &revision_handlers::service::RevisionListInstruments {
            resolve_start_duration: provider.latency_histogram_ms("test.resolve_start.duration"),
            relative_age_seconds: provider.length_histogram("test.relative_age_seconds", vec![1.0]),
            walk_duration: provider.latency_histogram_ms("test.walk.duration"),
        },
    )
    .await
    .map(drop)
}

#[tokio::test(start_paused = true)]
async fn a_revision_list_by_signature() {
    use revision_v1::revision_list_request::Start;
    check(
        [(first_revision as fn(&Fixture) -> Read, NOT_FOUND)],
        |fixture| {
            let start = Start::Signature(fixture.first.into());
            revision_list(fixture, start)
        },
    )
    .await;
}

async fn revision_info(
    fixture: Fixture,
    query: thin_client_v1::revision_info_request::Query,
) -> Result<(), Status> {
    thin_client_handlers::revision_info::handler(
        fixture.request(thin_client_v1::RevisionInfoRequest { query: Some(query) }),
        fixture.immutable_store,
        fixture.mutable_store,
        DEFAULT_HISTORY_STEP_SIZE,
        RevisionListAcceleration::default(),
    )
    .await
    .map(drop)
}

#[tokio::test(start_paused = true)]
async fn the_info_of_a_revision_by_signature() {
    use thin_client_v1::revision_info_request::Query;
    check(
        [(first_revision as fn(&Fixture) -> Read, NOT_FOUND)],
        |fixture| {
            let query = Query::Signature(fixture.first.into());
            revision_info(fixture, query)
        },
    )
    .await;
}

/// The number is found by a walk down from the latest revision, which reads the second.
#[tokio::test(start_paused = true)]
async fn the_info_of_a_revision_by_number() {
    use thin_client_v1::revision_info_request::Query;
    check(
        [
            (branch_latest as fn(&Fixture) -> Read, NOT_FOUND),
            (second_revision, NOT_FOUND),
        ],
        |fixture| {
            let query = Query::Identifier(fixture.first_identifier());
            revision_info(fixture, query)
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_thin_client_revision_diff() {
    use thin_client_v1::revision_diff_request::QueryFrom;
    use thin_client_v1::revision_diff_request::QueryTo;
    check(
        [
            (first_revision as fn(&Fixture) -> Read, NOT_FOUND),
            (second_revision, NOT_FOUND),
        ],
        |fixture| {
            thin_client_handlers::revision_diff::handler(
                fixture.request(thin_client_v1::RevisionDiffRequest {
                    query_from: Some(QueryFrom::SignatureFrom(fixture.first.into())),
                    query_to: Some(QueryTo::SignatureTo(fixture.second.into())),
                    autoresolve: false,
                }),
                fixture.immutable_store,
                fixture.mutable_store,
                allow_all_authorizer(),
                Default::default(),
                DEFAULT_HISTORY_STEP_SIZE,
                RevisionListAcceleration::default(),
            )
        },
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_thin_client_revision_tree() {
    use thin_client_v1::revision_tree_request::Query;
    check(
        [(first_revision as fn(&Fixture) -> Read, NOT_FOUND)],
        |fixture| {
            thin_client_handlers::revision_tree::handler(
                fixture.request(thin_client_v1::RevisionTreeRequest {
                    query: Some(Query::Signature(fixture.first.into())),
                    ..Default::default()
                }),
                fixture.immutable_store,
                fixture.mutable_store,
                allow_all_authorizer(),
                DEFAULT_HISTORY_STEP_SIZE,
                RevisionListAcceleration::default(),
            )
        },
    )
    .await;
}

/// A call that sets metadata from one blob to another.
#[derive(Clone, Copy, Debug)]
enum MetadataSet {
    LegacyBranch,
    LegacyRepository,
    Branch,
    Repository,
}

impl MetadataSet {
    const ALL: [Self; 4] = [
        Self::LegacyBranch,
        Self::LegacyRepository,
        Self::Branch,
        Self::Repository,
    ];

    async fn call(self, fixture: Fixture, current: Hash, proposed: Hash) -> Result<(), Status> {
        let authorizer = allow_all_authorizer();
        match self {
            Self::LegacyBranch => handlers::branch_metadata_set::handler(
                fixture.request(lore_proto::BranchMetadataSetRequest {
                    branch_id: fixture.branch.into(),
                    expected_hash: current.into(),
                    new_hash: proposed.into(),
                }),
                &authorizer,
                fixture.immutable_store,
                fixture.mutable_store,
            )
            .await
            .map(drop),
            Self::LegacyRepository => handlers::repository_metadata_set::handler(
                fixture.request(lore_proto::RepositoryMetadataSetRequest {
                    repository_id: fixture.repository.into(),
                    expected_hash: current.into(),
                    new_hash: proposed.into(),
                }),
                authorizer,
                fixture.immutable_store,
                fixture.mutable_store,
            )
            .await
            .map(drop),
            Self::Branch => revision_handlers::branch_metadata_set::handler(
                fixture.request(revision_v1::BranchMetadataSetRequest {
                    id: fixture.branch.into(),
                    expected: current.into(),
                    updated: proposed.into(),
                }),
                &authorizer,
                fixture.immutable_store,
                fixture.mutable_store,
            )
            .await
            .map(drop),
            Self::Repository => repository_handlers::repository_metadata_set::handler(
                fixture.request(repository_v1::RepositoryMetadataSetRequest {
                    id: fixture.repository.into(),
                    expected: current.into(),
                    updated: proposed.into(),
                }),
                authorizer,
                fixture.immutable_store,
                fixture.mutable_store,
            )
            .await
            .map(drop),
        }
    }
}

/// A metadata write names two blobs, the one it replaces and the one it proposes. A blob the store
/// doesn't hold is the caller's mistake, and one the store fails to read isn't.
#[tokio::test(start_paused = true)]
async fn the_blobs_a_metadata_set_names() {
    for set in MetadataSet::ALL {
        for replaced in [false, true] {
            check(
                [(revision_metadata as fn(&Fixture) -> Read, INVALID_ARGUMENT)],
                |fixture| {
                    let named = fixture.revision_metadata;
                    if replaced {
                        let proposed = fixture.branch_metadata;
                        set.call(fixture, named, proposed)
                    } else {
                        set.call(fixture, Hash::default(), named)
                    }
                },
            )
            .await;
        }
    }
}

/// A branch without a metadata pointer was never created.
#[tokio::test(start_paused = true)]
async fn the_branch_a_metadata_set_names() {
    check(
        [(branch_pointer as fn(&Fixture) -> Read, NOT_FOUND)],
        |fixture| {
            let metadata = fixture.branch_metadata;
            MetadataSet::Branch.call(fixture, metadata, metadata)
        },
    )
    .await;
}

/// How the content a store holds under a hash is damaged, where its sizes agree with each other.
#[derive(Clone, Copy, Debug)]
enum Damage {
    /// Its bytes are not those the hash names.
    ChangedBytes,
    /// Its record claims more than a fragment holds, for which a store refuses the read.
    ClaimsTooMuch,
}

impl Fixture {
    async fn with_damaged(mut self, hash: Hash, damage: Damage) -> Self {
        let address = lore_base::types::Address::zero_context_hash(hash);
        let held = self
            .immutable_store
            .clone()
            .get(self.repository, address)
            .await
            .expect("the store holds the content to damage");
        match damage {
            Damage::ChangedBytes => {
                let size_content = held.fragment.size_content;
                let plain = lore_storage::Fragment {
                    flags: 0,
                    size_payload: size_content as u32,
                    size_content,
                };
                let changed = Bytes::from(vec![0xff; size_content as usize]);
                accepting_unvalidated_puts(self.immutable_store.clone().put(
                    self.repository,
                    address,
                    plain,
                    Some(changed),
                    true,
                ))
                .await
                .expect("write other content under the hash");
            }
            Damage::ClaimsTooMuch => {
                self.immutable_store = HookedImmutableStore::wrap(
                    self.immutable_store,
                    move |call, _partition, read| {
                        if call == ImmutableCall::Get && read == address {
                            return Err(StoreError::from(Oversized {
                                context: "a fragment too large".into(),
                            }));
                        }
                        Ok(())
                    },
                );
            }
        }
        self
    }
}

/// Damaged content that a request names as a revision or as metadata isn't the caller's mistake.
#[tokio::test]
async fn damaged_content_a_request_names_is_an_internal_failure() {
    LORE_CONTEXT
        .scope(crate::util::test_support::setup_test_execution(), async {
            for damage in [Damage::ChangedBytes, Damage::ClaimsTooMuch] {
                let fixture = Box::pin(Fixture::seed()).await;
                let named = fixture.first;
                let fixture = fixture.with_damaged(named, damage).await;
                let described = handlers::revision_describe::handler(
                    fixture.request(lore_proto::RevisionDescribeRequest { id: named.into() }),
                    fixture.immutable_store,
                    fixture.mutable_store,
                )
                .await;
                assert_eq!(
                    described.map(drop).map_err(|status| status.code()),
                    Err(Code::Internal),
                    "a revision, {damage:?}"
                );

                for set in MetadataSet::ALL {
                    for replaced in [false, true] {
                        let fixture = Box::pin(Fixture::seed()).await;
                        let named = fixture.revision_metadata;
                        let fixture = fixture.with_damaged(named, damage).await;
                        let (current, proposed) = if replaced {
                            (named, fixture.branch_metadata)
                        } else {
                            (Hash::default(), named)
                        };
                        let answer = Box::pin(set.call(fixture, current, proposed)).await;
                        assert_eq!(
                            answer.map_err(|status| status.code()),
                            Err(Code::Internal),
                            "{set:?}, replaced {replaced}, {damage:?}"
                        );
                    }
                }
            }
        })
        .await;
}

/// Metadata stored as a fragment list with a damaged leaf isn't the caller's mistake, although the
/// list is what its hash names.
#[tokio::test]
async fn metadata_with_a_damaged_leaf_is_an_internal_failure() {
    LORE_CONTEXT
        .scope(crate::util::test_support::setup_test_execution(), async {
            for damage in [Damage::ChangedBytes, Damage::ClaimsTooMuch] {
                let fixture = Box::pin(Fixture::seed()).await;
                let mut large = Metadata::new();
                large
                    .set_binary("large", &vec![7; 300_000])
                    .expect("set a value of several fragments");
                let named = large
                    .serialize(fixture.context())
                    .await
                    .expect("serialize the metadata");
                let leaf = first_leaf(&fixture, named).await;
                let fixture = fixture.with_damaged(leaf, damage).await;

                let set = MetadataSet::Branch;
                let answer = Box::pin(set.call(fixture, Hash::default(), named)).await;

                assert_eq!(
                    answer.map_err(|status| status.code()),
                    Err(Code::Internal),
                    "{damage:?}"
                );
            }
        })
        .await;
}

/// Metadata stored as a fragment list whose record claims another size than its leaves hold isn't the
/// caller's mistake, although the list is what its hash names.
#[tokio::test]
async fn metadata_whose_list_claims_another_size_is_an_internal_failure() {
    LORE_CONTEXT
        .scope(crate::util::test_support::setup_test_execution(), async {
            let written = Box::pin(Fixture::seed()).await;
            let mut large = Metadata::new();
            large
                .set_binary("large", &vec![7; 300_000])
                .expect("set a value of several fragments");
            let named = large
                .serialize(written.context())
                .await
                .expect("serialize the metadata");
            let (root, list) = stored(&written, named).await;
            for claimed in [
                root.size_content - 1,
                root.size_content + 1,
                METADATA_MAX_SIZE as u64 + 1,
            ] {
                let fixture = Box::pin(Fixture::seed()).await;
                const ENTRY: usize = size_of::<lore_storage::FragmentReference>();
                for leaf in list.as_chunks::<ENTRY>().0 {
                    let leaf = Hash::from(&leaf[..size_of::<Hash>()]);
                    let (fragment, payload) = stored(&written, leaf).await;
                    store_as(&fixture, leaf, fragment, payload).await;
                }
                let claiming = lore_storage::Fragment {
                    size_content: claimed,
                    ..root
                };
                store_as(&fixture, named, claiming, list.clone()).await;

                let set = MetadataSet::Branch;
                let answer = Box::pin(set.call(fixture, Hash::default(), named)).await;

                assert_eq!(
                    answer.map_err(|status| status.code()),
                    Err(Code::Internal),
                    "{claimed} of {} bytes",
                    root.size_content
                );
            }
        })
        .await;
}

/// The fragment `fixture` holds at `hash`, and its payload as stored.
async fn stored(fixture: &Fixture, hash: Hash) -> (lore_storage::Fragment, Bytes) {
    fixture
        .immutable_store
        .clone()
        .get(
            fixture.repository,
            lore_base::types::Address::zero_context_hash(hash),
        )
        .await
        .and_then(lore_storage::StoreGetData::into_payload)
        .expect("the store holds the fragment")
}

async fn store_as(fixture: &Fixture, hash: Hash, fragment: lore_storage::Fragment, payload: Bytes) {
    accepting_unvalidated_puts(fixture.immutable_store.clone().put(
        fixture.repository,
        lore_base::types::Address::zero_context_hash(hash),
        fragment,
        Some(payload),
        true,
    ))
    .await
    .expect("store the fragment");
}

/// A list a caller wrote, each of whose entries gives a long leaf a range of one byte, is content it
/// named by mistake. Telling so reads one leaf more than the read of the content did.
#[tokio::test]
async fn a_list_of_leaves_longer_than_their_ranges_is_checked_with_one_read() {
    const ENTRIES: u64 = 50;
    LORE_CONTEXT
        .scope(crate::util::test_support::setup_test_execution(), async {
            let mut fixture = Box::pin(Fixture::seed()).await;
            let leaf = lore_revision::immutable::write(
                fixture.context(),
                Context::default(),
                Bytes::from(vec![7; 10_000]),
                lore_storage::WriteOptions::default(),
            )
            .await
            .expect("write the leaf")
            .hash;
            let entries: Vec<_> = (0..ENTRIES).map(|offset| (leaf, offset)).collect();
            let named = store_list(&fixture, &entries, ENTRIES).await;
            let reads = Arc::new(AtomicUsize::new(0));
            let counted = reads.clone();
            fixture.immutable_store = HookedImmutableStore::wrap(
                fixture.immutable_store,
                move |call, _partition, address| {
                    if call == ImmutableCall::Get && address.hash == leaf {
                        counted.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(())
                },
            );
            let whole = lore_revision::immutable::read(
                fixture.context(),
                lore_base::types::Address::zero_context_hash(named),
                None,
                lore_storage::ReadOptions::default(),
            )
            .await;
            assert_eq!(
                whole.map(|content| content.len() as u64).ok(),
                Some(ENTRIES)
            );
            let by_the_read = reads.swap(0, Ordering::Relaxed);

            let set = MetadataSet::Branch;
            let answer = Box::pin(set.call(fixture, Hash::default(), named)).await;

            assert_eq!(answer.map_err(|status| status.code()), INVALID_ARGUMENT);
            assert_eq!(reads.load(Ordering::Relaxed), by_the_read + 1);
        })
        .await;
}

/// The shape of a fragment list that a request names as metadata, which metadata isn't stored as.
#[derive(Clone, Copy, Debug)]
enum ListShape {
    NamesAList,
    StartsPastTheFirstByte,
    HoldsAHole,
    LacksItsLastLeaf,
    /// Its last leaf is damaged, and the store loses the first after the first read of the list.
    LosesALeafBeforeADamagedOne,
    /// Its record claims that it ends before its last leaf starts.
    EndsTooEarly,
}

/// A list of an unusual shape is content the request named by mistake, unless the store holds damage
/// in it.
#[tokio::test]
async fn a_list_of_an_unusual_shape_is_content_named_by_mistake() {
    const LEAF: u64 = 10_000;
    const LARGER_THAN_METADATA: u64 = METADATA_MAX_SIZE as u64 + 1;
    LORE_CONTEXT
        .scope(crate::util::test_support::setup_test_execution(), async {
            let missing = Hash::from([5; 32]);
            for (shape, answers) in [
                (ListShape::NamesAList, INVALID_ARGUMENT),
                (ListShape::StartsPastTheFirstByte, INVALID_ARGUMENT),
                (ListShape::HoldsAHole, INVALID_ARGUMENT),
                (ListShape::LacksItsLastLeaf, INVALID_ARGUMENT),
                (ListShape::LosesALeafBeforeADamagedOne, Err(Code::Internal)),
                (ListShape::EndsTooEarly, Err(Code::Internal)),
            ] {
                let mut fixture = Box::pin(Fixture::seed()).await;
                let leaf = lore_revision::immutable::write(
                    fixture.context(),
                    Context::default(),
                    Bytes::from(vec![7; LEAF as usize]),
                    lore_storage::WriteOptions::default(),
                )
                .await
                .expect("write the leaf")
                .hash;
                let hole = Hash::default();
                let (entries, size) = match shape {
                    ListShape::NamesAList => {
                        let inner = store_list(&fixture, &[(leaf, 0)], LEAF).await;
                        (vec![(inner, 0)], LARGER_THAN_METADATA)
                    }
                    ListShape::StartsPastTheFirstByte => (vec![(leaf, LEAF)], LEAF),
                    ListShape::HoldsAHole => (vec![(hole, 0), (leaf, LEAF)], 2 * LEAF),
                    ListShape::LacksItsLastLeaf => {
                        (vec![(leaf, 0), (missing, LEAF)], LARGER_THAN_METADATA)
                    }
                    ListShape::LosesALeafBeforeADamagedOne => {
                        let lost = lore_revision::immutable::write(
                            fixture.context(),
                            Context::default(),
                            Bytes::from(vec![8; LEAF as usize]),
                            lore_storage::WriteOptions::default(),
                        )
                        .await
                        .expect("write the leaf to lose")
                        .hash;
                        fixture = fixture.with_damaged(leaf, Damage::ClaimsTooMuch).await;
                        fixture.immutable_store =
                            losing_after_a_read(fixture.immutable_store, lost);
                        (vec![(lost, 0), (leaf, LEAF)], 2 * LEAF)
                    }
                    ListShape::EndsTooEarly => (vec![(leaf, 0), (leaf, LEAF)], LEAF / 2),
                };
                let named = store_list(&fixture, &entries, size).await;

                let set = MetadataSet::Branch;
                let answer = Box::pin(set.call(fixture, Hash::default(), named)).await;

                assert_eq!(answer.map_err(|status| status.code()), answers, "{shape:?}");
            }
        })
        .await;
}

/// `store`, which holds the fragment `hash` names for one read of it, and not after.
fn losing_after_a_read(store: Arc<dyn ImmutableStore>, hash: Hash) -> Arc<dyn ImmutableStore> {
    let read_once = AtomicBool::new(false);
    HookedImmutableStore::wrap(store, move |call, _partition, address| {
        if call == ImmutableCall::Get
            && address.hash == hash
            && read_once.swap(true, Ordering::Relaxed)
        {
            return Err(StoreError::from(AddressNotFound::from(address)));
        }
        Ok(())
    })
}

/// Stores the fragment list of `entries`, each a hash and the offset its content starts at, whose
/// record claims `size` bytes of content.
async fn store_list(fixture: &Fixture, entries: &[(Hash, u64)], size: u64) -> Hash {
    let entries: Vec<_> = entries
        .iter()
        .map(|&(hash, offset_content)| lore_storage::FragmentReference {
            hash,
            offset_content,
        })
        .collect();
    let list = Bytes::copy_from_slice(entries.as_bytes());
    let named = lore_storage::hash_slice(&list);
    let root = lore_storage::Fragment {
        flags: lore_storage::FragmentFlags::PayloadFragmented.bits(),
        size_payload: list.len() as u32,
        size_content: size,
    };
    store_as(fixture, named, root, list).await;
    named
}

/// A request cancelled while the leaves of the content it names are checked stops before the next.
#[tokio::test]
async fn a_check_of_leaves_stops_at_a_cancel() {
    LORE_CONTEXT
        .scope(crate::util::test_support::setup_test_execution(), async {
            let mut fixture = Box::pin(Fixture::seed()).await;
            let named = lore_revision::immutable::write(
                fixture.context(),
                Context::default(),
                Bytes::from_iter((0..75_000).flat_map(u32::to_le_bytes)),
                lore_storage::WriteOptions::default(),
            )
            .await
            .expect("write the content")
            .hash;
            let leaf = first_leaf(&fixture, named).await;
            let cancellation = Cancellation::new();
            let cancelled = cancellation.clone();
            let read_once = AtomicBool::new(false);
            fixture.immutable_store = HookedImmutableStore::wrap(
                fixture.immutable_store,
                move |call, _partition, address| {
                    if call == ImmutableCall::Get
                        && address.hash == leaf
                        && read_once.swap(true, Ordering::Relaxed)
                    {
                        cancelled.cancel();
                    }
                    Ok(())
                },
            );

            let set = MetadataSet::Branch;
            let answer = Box::pin(with_request_cancellation(
                cancellation,
                set.call(fixture, Hash::default(), named),
            ))
            .await;

            assert_eq!(answer.map_err(|status| status.code()), Err(Code::Cancelled));
        })
        .await;
}

/// A blob that isn't metadata, is of a version this build doesn't read, or is larger than metadata
/// can be, was read whole, so a metadata write that names it is the caller's mistake.
#[tokio::test]
async fn a_metadata_set_that_names_another_blob_is_an_invalid_argument() {
    LORE_CONTEXT
        .scope(crate::util::test_support::setup_test_execution(), async {
            let next_version = [0x6D65_7461_u32.to_le_bytes(), 2_u32.to_le_bytes()].concat();
            for content in [
                Bytes::from_static(b"not metadata"),
                Bytes::from(next_version),
                Bytes::from(vec![1; 300_000]),
                Bytes::from(vec![0; METADATA_MAX_SIZE + 1]),
            ] {
                for set in MetadataSet::ALL {
                    for replaced in [false, true] {
                        let fixture = Box::pin(Fixture::seed()).await;
                        let blob = lore_revision::immutable::write(
                            fixture.context(),
                            Context::default(),
                            content.clone(),
                            lore_storage::WriteOptions::default(),
                        )
                        .await
                        .expect("write the blob")
                        .hash;
                        let (current, proposed) = if replaced {
                            (blob, fixture.branch_metadata)
                        } else {
                            (Hash::default(), blob)
                        };
                        let answer = Box::pin(set.call(fixture, current, proposed)).await;
                        assert_eq!(
                            answer.map_err(|status| status.code()),
                            INVALID_ARGUMENT,
                            "{set:?}, replaced {replaced}, {} bytes",
                            content.len()
                        );
                    }
                }
            }
        })
        .await;
}
