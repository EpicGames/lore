// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The scope requests an instance sends, and the scope a branch create names.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use lore_base::error::NotFound;
use lore_base::types::BranchId;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::instance::InstanceId;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::lore::RepositoryId;
use lore_revision::repository::RemoteState;
use lore_revision::repository::RepositoryContext;
use lore_revision::scope;
use lore_revision::scope::Scope;
use lore_revision::scope::ScopeId;
use lore_revision::scope::remote;
use lore_transport::MetadataSetResult;
use lore_transport::ProtocolError;
use lore_transport::RepositoryData;
use lore_transport::RepositoryRenameError;
use lore_transport::Revision;
use lore_transport::ScopeQuery;
use lore_transport::ScopeRequestError;
use lore_transport::error::scope_request_error;
use lore_transport::traits::Repository;

use crate::helper::committed_repository;
use crate::helper::in_memory;
use crate::helper::test_execution_with;
use crate::refusal::CachedConnection;
use crate::refusal::RefusingProtocol;
use crate::refusal::RefusingRevision;
use crate::refusal::connected;
use crate::refusal::reopened;

/// What a [`ScopeService`] answers.
enum Serves {
    /// Nothing: it is the repository service of a server that predates scopes, which answers every
    /// scope request as unimplemented.
    NoScopes,
    /// The scopes its lookups answer, by ID or by name, and success for every write.
    Scopes(Vec<Scope>),
}

/// A repository service that answers the scope requests as [`Serves`] says, and counts the writes
/// it answers. A repository query answers `NotFound`.
struct ScopeService {
    serves: Serves,
    writes: AtomicUsize,
}

impl ScopeService {
    /// The answer to the scope write `verb` of `scope`.
    fn write(&self, verb: &str, scope: Scope) -> Result<Scope, ScopeRequestError> {
        match self.serves {
            Serves::NoScopes => Err(scope_request_error(tonic::Status::unimplemented(""), verb)),
            Serves::Scopes(_) => {
                self.writes.fetch_add(1, Ordering::Relaxed);
                Ok(scope)
            }
        }
    }
}

/// The live scope `id` named `name`.
fn scope_named(id: ScopeId, name: &str) -> Scope {
    Scope {
        id,
        name: name.to_string(),
        creator: String::new(),
        created: 0,
        archived: false,
    }
}

#[async_trait]
impl Repository for ScopeService {
    async fn create(
        &self,
        _: RepositoryId,
        _: &str,
        _: &str,
        _: Context,
        _: &str,
        _: &str,
        _: u64,
    ) -> Result<RepositoryData, ProtocolError> {
        unreachable!("no scope request creates a repository")
    }

    async fn delete(&self, _: RepositoryId) -> Result<(), ProtocolError> {
        unreachable!("no scope request deletes a repository")
    }

    async fn rename(&self, _: RepositoryId, _: &str) -> Result<(), RepositoryRenameError> {
        unreachable!("no scope request renames a repository")
    }

    async fn query(
        &self,
        _: Option<RepositoryId>,
        _: Option<&str>,
    ) -> Result<RepositoryData, ProtocolError> {
        Err(ProtocolError::from(NotFound))
    }

    async fn list(&self) -> Result<Vec<RepositoryData>, ProtocolError> {
        unreachable!("no scope request lists repositories")
    }

    async fn metadata_get(&self, _: RepositoryId) -> Result<Hash, ProtocolError> {
        unreachable!("no scope request reads repository metadata")
    }

    async fn metadata_set(
        &self,
        _: RepositoryId,
        _: Hash,
        _: Hash,
    ) -> Result<MetadataSetResult, ProtocolError> {
        unreachable!("no scope request writes repository metadata")
    }

    async fn scope_create(
        &self,
        _: RepositoryId,
        id: ScopeId,
        name: &str,
    ) -> Result<Scope, ScopeRequestError> {
        self.write("scope create", scope_named(id, name))
    }

    async fn scope_get(
        &self,
        _: RepositoryId,
        query: ScopeQuery<'_>,
    ) -> Result<Scope, ScopeRequestError> {
        let Serves::Scopes(scopes) = &self.serves else {
            return Err(scope_request_error(
                tonic::Status::unimplemented(""),
                "scope lookup",
            ));
        };
        scopes
            .iter()
            .find(|scope| match query {
                ScopeQuery::Id(id) => scope.id == id,
                ScopeQuery::Name(name) => scope.name == name,
            })
            .cloned()
            .ok_or_else(|| ScopeRequestError::from(NotFound))
    }

    async fn scope_rename(
        &self,
        _: RepositoryId,
        id: ScopeId,
        name: &str,
    ) -> Result<Scope, ScopeRequestError> {
        self.write("scope rename", scope_named(id, name))
    }

    async fn scope_archive(
        &self,
        _: RepositoryId,
        id: ScopeId,
    ) -> Result<Scope, ScopeRequestError> {
        self.write("scope archive", scope_named(id, ""))
    }
}

/// A connection to a remote whose repository service is a [`ScopeService`] that serves `serves`,
/// and whose revision service of `repository` is `revision` where set, opened for `repository`,
/// and the service.
async fn scope_remote(
    repository: RepositoryId,
    serves: Serves,
    revision: Option<Arc<dyn Revision>>,
) -> (CachedConnection, Arc<ScopeService>) {
    let service = Arc::new(ScopeService {
        serves,
        writes: AtomicUsize::new(0),
    });
    let protocol = RefusingProtocol::serving_repository(service.clone());
    let protocol = match revision {
        Some(revision) => protocol.with_revision(repository, revision),
        None => protocol,
    };
    (connected(Arc::new(protocol), repository).await, service)
}

/// Runs `body` with `globals`.
async fn with_globals<F: Future>(globals: LoreGlobalArgs, body: F) -> F::Output {
    Box::pin(lore_base::runtime::LORE_CONTEXT.scope(test_execution_with(globals), body)).await
}

/// A dry run of a scope write checks its arguments and sends nothing to the remote.
#[tokio::test]
async fn a_dry_run_of_a_scope_write_sends_no_request() {
    let globals = LoreGlobalArgs {
        dry_run: 1,
        ..LoreGlobalArgs::default()
    };
    with_globals(globals, async {
        let id = RepositoryId::from(uuid::Uuid::now_v7());
        let (remote, service) = scope_remote(id, Serves::Scopes(Vec::new()), None).await;
        let (immutable, mutable) = lore_revision::repository::create_client_memory_stores()
            .await
            .expect("in-memory stores should be creatable");
        let repository = Arc::new(
            RepositoryContext::new_with_state(
                None,
                immutable,
                mutable,
                id,
                InstanceId::default(),
                RemoteState::Connected(remote.0.clone()),
                Arc::default(),
                None,
            )
            .with_write_token(in_memory::token()),
        );
        let scope = ScopeId::from([2u8; 16]).to_string();

        remote::create(repository.clone(), "release", "")
            .await
            .expect("a dry run of a create");
        remote::create(repository.clone(), "release", &scope)
            .await
            .expect("a dry run of a create under an ID");
        remote::rename(repository.clone(), &scope, "release")
            .await
            .expect("a dry run of a rename");
        remote::archive(repository.clone(), &scope)
            .await
            .expect("a dry run of an archive");

        assert_eq!(service.writes.load(Ordering::Relaxed), 0);
    })
    .await;
}

/// Whether a branch create failed as a case expects.
type Refusal = fn(&branch::create::CreateError) -> bool;

/// A branch create that names a scope fails before it creates the branch: as `NotSupported`
/// against a server that predates scopes, as `NotFound` for a scope the remote doesn't hold, and as
/// `InvalidArguments` for an archived scope, named by its ID. The remote holds no branch, so a
/// create past the scope's checks would write the branch.
#[tokio::test]
async fn a_branch_create_naming_a_scope_it_cannot_create_in_creates_nothing() {
    with_globals(LoreGlobalArgs::default(), async {
        let archived = Scope {
            archived: true,
            ..scope_named(ScopeId::from([3u8; 16]), "")
        };
        let archived_id = archived.id.to_string();
        let cases: [(&str, &str, Serves, Refusal); 3] = [
            ("no scopes", "release", Serves::NoScopes, |err| {
                err.is_not_supported()
            }),
            ("unknown", "release", Serves::Scopes(Vec::new()), |err| {
                err.is_not_found()
            }),
            (
                "archived",
                &archived_id,
                Serves::Scopes(vec![archived]),
                |err| err.is_invalid_arguments(),
            ),
        ];
        for (name, named, serves, expected) in cases {
            let (repository, tempdir) = committed_repository("", &[]).await;
            let holding_none: Arc<dyn Revision> = Arc::new(RefusingRevision::holding_none());
            let (remote, _service) = scope_remote(repository.id, serves, Some(holding_none)).await;
            let repository = reopened(&repository, &tempdir, Ok(remote.0.clone()));
            let token = repository
                .try_write_token()
                .expect("The repository was opened for writing");

            let created = branch::create::create(
                repository.clone(),
                token,
                "feature".to_string(),
                None,
                String::new(),
                Some(named),
                false,
            )
            .await;

            assert!(created.as_ref().is_err_and(expected), "{name}: {created:?}");
            let mapped = branch::load_name_to_id(repository.clone(), "feature").await;
            assert!(
                mapped.as_ref().is_err_and(|err| err.is_branch_not_found()),
                "{name}: {mapped:?}"
            );
        }
    })
    .await;
}

/// A rename, an archive and a create of the default scope's ID, or of an ID that isn't the
/// hexadecimal form of a non-zero 16-byte ID, and a create or a rename to a name a scope can't
/// take, fail with `InvalidArguments` before any request.
#[tokio::test]
async fn invalid_scope_writes_are_refused_before_any_request() {
    with_globals(LoreGlobalArgs::default(), async {
        let id = RepositoryId::from(uuid::Uuid::now_v7());
        let (remote, service) = scope_remote(id, Serves::Scopes(Vec::new()), None).await;
        let (immutable, mutable) = lore_revision::repository::create_client_memory_stores()
            .await
            .expect("in-memory stores should be creatable");
        let repository = Arc::new(RepositoryContext::new_with_state(
            None,
            immutable,
            mutable,
            id,
            InstanceId::default(),
            RemoteState::Connected(remote.0.clone()),
            Arc::default(),
            None,
        ));
        let default = scope::default_scope_id(id).to_string();
        let zero = ScopeId::default().to_string();
        let short = "ab".repeat(15);
        let valid = ScopeId::from([2u8; 16]).to_string();

        let refusals = [
            remote::rename(repository.clone(), &default, "renamed").await,
            remote::archive(repository.clone(), &default).await,
            remote::create(repository.clone(), "restored", &default).await,
            remote::rename(repository.clone(), &zero, "renamed").await,
            remote::archive(repository.clone(), &zero).await,
            remote::create(repository.clone(), "restored", &zero).await,
            remote::archive(repository.clone(), &short).await,
            remote::archive(repository.clone(), "not an id").await,
            remote::create(repository.clone(), &valid, "").await,
            remote::create(repository.clone(), "Default", "").await,
            remote::rename(repository.clone(), &valid, "default").await,
        ];

        assert!(
            refusals.iter().all(|refusal| refusal
                .as_ref()
                .is_err_and(|err| err.is_invalid_arguments())),
            "{refusals:?}"
        );
        assert_eq!(service.writes.load(Ordering::Relaxed), 0);
    })
    .await;
}

/// A branch create whose ID names an archived branch restores it in the scope it names, which the
/// branch's local metadata records, the default scope included, and keeps the branch's scope where
/// it names none.
#[tokio::test]
async fn a_restore_records_the_scope_it_names_and_keeps_the_branchs_otherwise() {
    with_globals(LoreGlobalArgs::default(), async {
        let (repository, tempdir) = committed_repository("", &[]).await;
        let release = ScopeId::from([4u8; 16]);
        let default = scope::default_scope_id(repository.id);
        let scopes = Serves::Scopes(vec![
            scope_named(release, "release"),
            scope_named(default, "default"),
        ]);
        let holding_none: Arc<dyn Revision> = Arc::new(RefusingRevision::holding_none());
        let (remote, _service) = scope_remote(repository.id, scopes, Some(holding_none)).await;
        let repository = reopened(&repository, &tempdir, Ok(remote.0.clone()));
        let token = repository
            .try_write_token()
            .expect("The repository was opened for writing");
        let create = |name: String, id: Option<BranchId>, scope: Option<&'static str>| {
            branch::create::create(
                repository.clone(),
                token,
                name,
                id,
                String::new(),
                scope,
                false,
            )
        };

        for (index, created_in, restored_in, recorded) in [
            (0, None, Some("release"), Some(release)),
            (1, Some("release"), None, Some(release)),
            (2, Some("release"), Some("default"), Some(default)),
        ] {
            let name = format!("feature-{index}");
            create(name.clone(), None, created_in)
                .await
                .expect("the branch is created");
            let id = branch::load_name_to_id(repository.clone(), &name)
                .await
                .expect("the branch's name maps to it");
            create(format!("off-{index}"), None, None)
                .await
                .expect("another branch is created and made current");
            branch::delete(repository.clone(), id)
                .await
                .expect("the branch is archived");

            create(name.clone(), Some(id), restored_in)
                .await
                .unwrap_or_else(|err| panic!("{name}: {err:?}"));

            let (_, metadata) = branch::local_metadata(repository.clone(), id)
                .await
                .expect("reading the branch's local metadata")
                .expect("the branch has local metadata");
            assert_eq!(
                branch::recorded_scope(&metadata).ok(),
                Some(recorded),
                "{name}"
            );
        }
    })
    .await;
}

/// A branch create records in the branch's local metadata the scope it names, and none where it
/// names none, which leaves the branch to inherit its scope on the server.
#[tokio::test]
async fn a_create_records_the_scope_it_names_and_none_otherwise() {
    with_globals(LoreGlobalArgs::default(), async {
        let (repository, tempdir) = committed_repository("", &[]).await;
        let release = ScopeId::from([4u8; 16]);
        let scopes = Serves::Scopes(vec![
            scope_named(release, "release"),
            scope_named(scope::default_scope_id(repository.id), "default"),
        ]);
        let holding_none: Arc<dyn Revision> = Arc::new(RefusingRevision::holding_none());
        let (remote, _service) = scope_remote(repository.id, scopes, Some(holding_none)).await;
        let repository = reopened(&repository, &tempdir, Ok(remote.0.clone()));
        let token = repository
            .try_write_token()
            .expect("The repository was opened for writing");

        for (name, named, recorded) in [
            ("inheriting", None, None),
            ("named", Some("release"), Some(release)),
        ] {
            branch::create::create(
                repository.clone(),
                token,
                name.to_string(),
                None,
                String::new(),
                named,
                false,
            )
            .await
            .unwrap_or_else(|err| panic!("{name}: {err:?}"));
            let id = branch::load_name_to_id(repository.clone(), name)
                .await
                .expect("the branch's name maps to it");
            let (_, metadata) = branch::local_metadata(repository.clone(), id)
                .await
                .expect("reading the branch's local metadata")
                .expect("the branch has local metadata");
            assert_eq!(
                branch::recorded_scope(&metadata).ok(),
                Some(recorded),
                "{name}"
            );
        }
    })
    .await;
}
