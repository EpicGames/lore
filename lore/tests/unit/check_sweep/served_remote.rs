// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A remote that serves the repositories of instances this process holds open.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;

use async_trait::async_trait;
use bytes::Bytes;
use lore_base::error::Disconnected;
use lore_base::error::NotFound;
use lore_base::types::Address;
use lore_base::types::BranchId;
use lore_base::types::BranchPoint;
use lore_base::types::Context;
use lore_base::types::Fragment;
use lore_base::types::Hash;
use lore_base::types::KeyType;
use lore_base::types::Partition;
use lore_base::types::RepositoryId;
use lore_base::types::Scope;
use lore_base::types::VerifyResult;
use lore_revision::branch;
use lore_revision::branch::BranchError;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::repository;
use lore_revision::repository::RepositoryAccess;
use lore_revision::repository::RepositoryContext;
use lore_revision::scope::ScopeId;
use lore_storage::StoreError;
use lore_storage::StoreMatch;
use lore_storage::StoreMatchResult;
use lore_transport::Admin;
use lore_transport::BranchListResponse;
use lore_transport::BranchPushError;
use lore_transport::BranchPushResponse;
use lore_transport::BranchQueryResponse;
use lore_transport::BranchRecord;
use lore_transport::Connection;
use lore_transport::Environment;
use lore_transport::Lock;
use lore_transport::MetadataSetResult;
use lore_transport::Protocol;
use lore_transport::ProtocolError;
use lore_transport::Repository;
use lore_transport::RepositoryData;
use lore_transport::RepositoryRenameError;
use lore_transport::Revision;
use lore_transport::RevisionItem;
use lore_transport::RevisionListIdentifier;
use lore_transport::RevisionListResponse;
use lore_transport::RevisionListStart;
use lore_transport::ScopeLookup;
use lore_transport::ScopeQuery;
use lore_transport::ScopeRequestError;
use lore_transport::Storage;
use lore_transport::SuppliedCredentials;
use lore_transport::auth::AuthEndpoint;
use lore_transport::quic::client::CongestionAlgorithm;
use lore_transport::quic::storage_service::QueryStatus;
use lore_transport::test_util::held_protocol::Unauthenticated;
use lore_transport::test_util::held_protocol::register_scheme;

use super::HeldService;

/// The most revisions a page of a revision listing holds, as Lore Server sends them.
const LISTED_PER_PAGE: usize = 100;

/// Every repository the served remotes of this process serve, kept as long as the process runs, as
/// the registration of each remote's scheme keeps the remote.
static SERVED: Mutex<Vec<Arc<ServedRepository>>> = Mutex::new(Vec::new());

/// What a [`Served`] remote reports of a repository it serves: its default branch and that
/// branch's latest revision.
#[derive(Clone, Copy)]
pub(crate) struct ServedRecords {
    pub(crate) branch: BranchId,
    pub(crate) latest: Hash,
}

/// A repository a [`Served`] remote serves under `name`: the repository of the instance at `root`,
/// which `source` holds open other than while [`while_at_rest`] runs over it; each read of the
/// source holds it open until the read ends. Its revision service answers a query of any branch
/// the source holds, by id or name, other than one a test names ([`Unreachable`]), with the
/// branch's latest and metadata as the source holds them when asked, the metadata of any such
/// branch, and a listing of the revisions from one on back along their first parents. A storage
/// session of its partition answers what the source's stores hold, and which addresses they hold,
/// and takes each put and keeps nothing.
struct ServedRepository {
    root: PathBuf,
    id: RepositoryId,
    source: tokio::sync::RwLock<Option<Arc<RepositoryContext>>>,
    name: String,
    metadata: Hash,
    default_branch: BranchId,
    /// The queries the repository answers as unreachable, each with how many of its queries were
    /// asked.
    unreachable: Mutex<Vec<(Unreachable, usize)>>,
}

/// The branch queries a [`Served`] remote answers as a remote that can't be reached answers them:
/// of the queries of `branch`, by its ID or by its name `name`, numbered from one from when a test
/// names them ([`Served::answer_unreachable`]), those numbered as in `at`.
#[derive(Clone, Debug)]
pub(crate) struct Unreachable {
    pub(crate) branch: BranchId,
    pub(crate) name: String,
    pub(crate) at: Vec<usize>,
}

impl Unreachable {
    /// Whether the query numbered `asked` is one the remote answers as unreachable.
    fn answers(&self, asked: usize) -> bool {
        self.at.contains(&asked)
    }

    /// The queries as a line [`Self::parse`] reads back.
    pub(crate) fn line(&self) -> String {
        let at: Vec<String> = self.at.iter().map(usize::to_string).collect();
        format!("{} {} {}", self.branch, at.join(","), self.name)
    }

    /// The queries a line of [`Self::line`] names.
    pub(crate) fn parse(line: &str) -> Self {
        let parts: Vec<&str> = line.splitn(3, ' ').collect();
        Self {
            branch: parts[0].parse().expect("a branch ID"),
            at: parts[1]
                .split(',')
                .map(|number| number.parse().expect("a number"))
                .collect(),
            name: parts[2].to_owned(),
        }
    }
}

impl ServedRepository {
    /// The repository's records, as the source holds them now.
    async fn records(&self) -> ServedRecords {
        let branch = self
            .branch(Some(self.default_branch), None)
            .await
            .expect("the source's default branch");
        ServedRecords {
            branch: self.default_branch,
            latest: branch.latest,
        }
    }

    /// Whether the query of the branch `id` or `name` names, asked now, is one the repository
    /// answers as unreachable ([`Unreachable`]).
    fn unreachable(&self, id: Option<BranchId>, name: Option<&str>) -> bool {
        let mut named = self.unreachable.lock().unwrap();
        let Some((queries, asked)) = named
            .iter_mut()
            .find(|(queries, _)| id == Some(queries.branch) || name == Some(queries.name.as_str()))
        else {
            return false;
        };
        *asked += 1;
        queries.answers(*asked)
    }

    /// The source, held open until the guard drops.
    async fn source(&self) -> tokio::sync::RwLockReadGuard<'_, Arc<RepositoryContext>> {
        tokio::sync::RwLockReadGuard::map(self.source.read().await, |source| {
            source.as_ref().expect("the source is open")
        })
    }

    /// What the source's stores hold at `address`, `NotFound` where they hold nothing.
    async fn serve(&self, address: Address) -> Result<(Fragment, Bytes), ProtocolError> {
        let stored = self
            .source()
            .await
            .immutable_store()
            .get(self.id, address)
            .await
            .map_err(|err| match err {
                StoreError::AddressNotFound(_) => ProtocolError::from(NotFound),
                err => ProtocolError::internal(err.to_string()),
            })?;
        let payload = stored
            .payload
            .ok_or_else(|| ProtocolError::internal("the source holds no payload"))?;
        Ok((stored.fragment, payload))
    }

    /// For each of `addresses`, whether the source's stores hold it under its context, as a query
    /// of a storage session answers.
    async fn holds(&self, addresses: &[Address]) -> Result<Bytes, ProtocolError> {
        let mut found = vec![StoreMatchResult::default(); addresses.len()];
        self.source()
            .await
            .immutable_store()
            .query(self.id, addresses, &mut found)
            .await
            .map_err(|err| ProtocolError::internal(err.to_string()))?;
        Ok(found
            .iter()
            .map(|found| match found.match_made {
                StoreMatch::MatchFull => QueryStatus::ExistFullMatch as u8,
                _ => QueryStatus::NotFound as u8,
            })
            .collect())
    }

    /// The record of the branch `id` names, or `name` where no id is given, as the source holds it,
    /// `NotFound` where the source holds no such branch or no latest for it.
    async fn branch(
        &self,
        id: Option<BranchId>,
        name: Option<&str>,
    ) -> Result<BranchRecord, ProtocolError> {
        let source = self.source().await;
        let id = match (id, name) {
            (Some(id), _) => id,
            (None, Some(name)) => branch::load_name_to_id_local(source.clone(), name)
                .await
                .map_err(branch_read_failed)?,
            (None, None) => return Err(NotFound.into()),
        };
        let latest = branch::load_latest_local(source.clone(), id)
            .await
            .map_err(branch_read_failed)?;
        let (metadata, described) = branch::local_metadata(source.clone(), id)
            .await
            .map_err(branch_read_failed)?
            .ok_or_else(|| ProtocolError::from(NotFound))?;
        Ok(BranchRecord {
            id,
            name: branch::name(&described).unwrap_or_default().to_owned(),
            latest,
            metadata,
            ..BranchRecord::default()
        })
    }

    /// The revision `revision` as an item of a revision listing, with the first of its parents.
    async fn listed(&self, revision: Hash) -> Result<(RevisionItem, Hash), ProtocolError> {
        let (fragment, payload) = self
            .serve(Address {
                hash: revision,
                context: Context::default(),
            })
            .await?;
        let (_, state) = lore_storage::expand_payload(fragment, payload)
            .map_err(|err| ProtocolError::internal(err.to_string()))?;
        let mut item = RevisionItem {
            number: 0,
            signature: revision,
            metadata: Hash::default(),
            state,
        };
        let state = lore_revision::find::verified_state(&item)
            .ok_or_else(|| ProtocolError::internal("the source holds no state of the revision"))?;
        item.number = state.revision_number;
        item.metadata = state.metadata_hash();
        Ok((item, state.parent[0]))
    }

    /// The revision numbered `number` on `branch` as an item of a revision listing, with the first
    /// of its parents, found from the branch's latest back along first parents; `NotFound` where
    /// the branch holds no such number.
    async fn numbered(
        &self,
        branch: BranchId,
        number: u64,
    ) -> Result<(RevisionItem, Hash), ProtocolError> {
        let mut revision = self.branch(Some(branch), None).await?.latest;
        while !revision.is_zero() {
            let (item, parent) = self.listed(revision).await?;
            if item.number <= number {
                return if item.number == number {
                    Ok((item, parent))
                } else {
                    Err(NotFound.into())
                };
            }
            revision = parent;
        }
        Err(NotFound.into())
    }

    /// The repository's answer to a query.
    fn repository_data(&self) -> RepositoryData {
        RepositoryData {
            id: self.id,
            name: self.name.clone(),
            metadata: self.metadata,
        }
    }
}

/// A remote whose server advertises no authentication and serves the repositories of instances
/// this process holds open, each as [`ServedRepository`] describes: its repository service answers
/// a query of a served repository's name or id, their list and each one's metadata, and its
/// storage service opens a session of a served repository's partition, or of the zero partition,
/// which it serves as the repository its URL names. It answers a load of a mutable value as
/// holding none, and refuses every other request, among them the create, delete, push and list of
/// branches, every metadata set, scopes, and the lock and administration services. The queries of a
/// branch a test names ([`Served::answer_unreachable`]) it answers as a remote that can't be
/// reached answers them.
pub(crate) struct Served {
    repositories: Vec<Arc<ServedRepository>>,
    /// The gate each connect of the repository service passes.
    pub(crate) repository_service: HeldService,
}

impl Served {
    /// The records of the repository the remote's URL names, as its instance holds them now.
    pub(crate) async fn records(&self) -> ServedRecords {
        self.repositories[0].records().await
    }

    /// Answers the queries each of `queries` names of the repository the remote's URL names as a
    /// remote that can't be reached answers them, numbered from now on, in place of those named
    /// before.
    pub(crate) fn answer_unreachable(&self, queries: &[Unreachable]) {
        *self.repositories[0].unreachable.lock().unwrap() =
            queries.iter().map(|queries| (queries.clone(), 0)).collect();
    }

    /// The served repository of the storage session `session`, as [`Storage::session_start`]
    /// answers it, `NotFound` for a session it did not answer.
    fn session(&self, session: u32) -> Result<&ServedRepository, ProtocolError> {
        usize::try_from(session)
            .ok()
            .and_then(|index| self.repositories.get(index))
            .map(AsRef::as_ref)
            .ok_or_else(|| NotFound.into())
    }

    /// The served repository `id` names.
    fn repository(&self, id: RepositoryId) -> Option<&Arc<ServedRepository>> {
        self.repositories.iter().find(|served| served.id == id)
    }
}

/// The answer to a request whose read of a branch record of a source failed with `err`: `NotFound`
/// where the source holds no such record.
fn branch_read_failed(err: BranchError) -> ProtocolError {
    if err.is_branch_not_found() {
        NotFound.into()
    } else {
        ProtocolError::internal(err.to_string())
    }
}

/// The refusal of a request the served remote does not serve.
fn not_served() -> ProtocolError {
    ProtocolError::internal("the served remote doesn't serve this request")
}

/// The served remote, registered under a scheme of its own, and the URL of the repository it serves
/// first.
pub(crate) struct ServedRemote {
    pub(crate) served: Arc<Served>,
    pub(crate) url: String,
    /// The URL of the remote's server, which the URL of each repository it serves extends.
    pub(crate) server: String,
}

/// A remote serving the repository of each instance of `sources`, which the call opens and holds
/// open, as [`Served`] describes, named as given there. Its URL names the first.
pub(crate) async fn serve(sources: &[(&Path, &str)]) -> ServedRemote {
    let execution = lore::call::setup_execution(LoreGlobalArgs::default(), None);
    let served = lore_base::runtime::LORE_CONTEXT
        .scope(execution, async {
            let mut repositories = Vec::new();
            for &(source, name) in sources {
                let served = Arc::new(served_repository(source, name).await);
                SERVED.lock().unwrap().push(served.clone());
                repositories.push(served);
            }
            Arc::new(Served {
                repositories,
                repository_service: HeldService::default(),
            })
        })
        .await;
    let scheme = register_scheme(Arc::new(ServedProtocol(served.clone())));
    let server = format!("{scheme}://remote.invalid");
    ServedRemote {
        url: format!("{server}/{}", sources[0].1),
        served,
        server,
    }
}

/// Runs `work` once nothing in this process holds any of the instances at `roots` open
/// ([`super::at_rest`]), and answers what it answers. Each served repository whose source is at
/// one of those paths, as it was served, releases its hold on the source until `work` has
/// returned, then holds it open again; a read of the source asked meanwhile waits until then. Not
/// while a call on one of them is in flight: [`super::at_rest`] waits for the call, which can wait
/// for a read of the source through its remote.
pub(crate) async fn while_at_rest<T>(roots: &[&Path], work: impl FnOnce() -> T) -> T {
    let serving: Vec<Arc<ServedRepository>> = SERVED
        .lock()
        .unwrap()
        .iter()
        .filter(|served| roots.contains(&served.root.as_path()))
        .cloned()
        .collect();
    let mut released = Vec::with_capacity(serving.len());
    for served in &serving {
        let mut source = served.source.write().await;
        *source = None;
        released.push((served, source));
    }
    for root in roots {
        super::at_rest(root).await;
    }
    let done = work();
    for (served, mut source) in released {
        *source = Some(opened(&served.root, globals_offline()).await);
    }
    done
}

/// The repositories `sources` names, each by the path of the instance holding it and the name it is
/// served under, as text [`serve_copies`] reads: a line of the name and the path for each.
pub(crate) fn described(sources: &[(&Path, &str)]) -> String {
    sources
        .iter()
        .map(|(source, name)| format!("{name}\t{}\n", source.display()))
        .collect()
}

/// A remote serving copies of the instances `sources` names, as [`described`] writes them, under
/// the names it gives, named as the remote of the instance at `root`. The copies are made in
/// `directory`, while the process serving the instances runs this one inside [`while_at_rest`]
/// over them. `None` where `sources` names no instance.
pub(crate) async fn serve_copies(
    sources: &str,
    directory: &Path,
    root: &Path,
) -> Option<ServedRemote> {
    let copies: Vec<(std::path::PathBuf, &str)> = sources
        .lines()
        .map(|line| {
            let (name, source) = line.split_once('\t').expect("a name and a path");
            let copy = directory.join(name);
            super::copy_directory(Path::new(source), &copy);
            (copy, name)
        })
        .collect();
    if copies.is_empty() {
        return None;
    }
    let named: Vec<(&Path, &str)> = copies
        .iter()
        .map(|(copy, name)| (copy.as_path(), *name))
        .collect();
    let remote = serve(&named).await;
    super::name_the_remote_at(root, &remote.server);
    Some(remote)
}

/// The instance at `root`, opened read-only under `globals`, as a served remote holds its source.
async fn opened(root: &Path, globals: LoreGlobalArgs) -> Arc<RepositoryContext> {
    let execution = lore::call::setup_execution(globals, None);
    lore_base::runtime::LORE_CONTEXT
        .scope(
            execution,
            repository::load_and_connect(root, RepositoryAccess::ReadOnly),
        )
        .await
        .expect("open the source")
}

/// The globals of an open of a source after the first, which reads the source's stores alone and
/// so needs no remote.
fn globals_offline() -> LoreGlobalArgs {
    LoreGlobalArgs {
        offline: 1,
        ..LoreGlobalArgs::default()
    }
}

/// The repository of the instance at `source`, opened and held open ([`opened`]), served under
/// `name`.
async fn served_repository(source: &Path, name: &str) -> ServedRepository {
    let context = opened(source, LoreGlobalArgs::default()).await;
    let metadata = repository::metadata_hash(context.clone())
        .await
        .expect("the source's metadata");
    let described = repository::metadata(context.clone(), metadata)
        .await
        .expect("the source's metadata");
    ServedRepository {
        root: source.to_path_buf(),
        id: context.id,
        source: tokio::sync::RwLock::new(Some(context)),
        name: name.to_owned(),
        metadata,
        default_branch: described.default_branch,
        unreachable: Mutex::default(),
    }
}

/// The protocol of a [`Served`] remote.
struct ServedProtocol(Arc<Served>);

#[async_trait]
impl Protocol for ServedProtocol {
    async fn storage(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        partition: Partition,
        _: usize,
        _: &Arc<SuppliedCredentials>,
        _: CongestionAlgorithm,
    ) -> Result<Arc<dyn Storage>, ProtocolError> {
        if !partition.is_zero() && self.0.repository(partition).is_none() {
            return Err(Disconnected.into());
        }
        Ok(self.0.clone())
    }

    async fn revision(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        repository: RepositoryId,
        _: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<dyn Revision>, ProtocolError> {
        match self.0.repository(repository) {
            Some(served) => Ok(served.clone()),
            None => Err(Disconnected.into()),
        }
    }

    async fn repository(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        _: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<dyn Repository>, ProtocolError> {
        self.0.repository_service.pass().await;
        Ok(self.0.clone())
    }

    async fn admin(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        _: RepositoryId,
        _: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<dyn Admin>, ProtocolError> {
        Err(Disconnected.into())
    }

    async fn lock(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        _: RepositoryId,
        _: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<dyn Lock>, ProtocolError> {
        Err(Disconnected.into())
    }

    async fn environment(
        &self,
        _: Weak<Connection>,
        _: &str,
    ) -> Result<Arc<dyn Environment>, ProtocolError> {
        Ok(Arc::new(Unauthenticated))
    }
}

#[async_trait]
impl Repository for Served {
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
        Err(not_served())
    }

    async fn delete(&self, _: RepositoryId) -> Result<(), ProtocolError> {
        Err(not_served())
    }

    async fn rename(&self, _: RepositoryId, _: &str) -> Result<(), RepositoryRenameError> {
        Err(not_served().into())
    }

    async fn query(
        &self,
        id: Option<RepositoryId>,
        name: Option<&str>,
    ) -> Result<RepositoryData, ProtocolError> {
        self.repositories
            .iter()
            .find(|served| id == Some(served.id) || name == Some(served.name.as_str()))
            .map(|served| served.repository_data())
            .ok_or_else(|| NotFound.into())
    }

    async fn list(&self) -> Result<Vec<RepositoryData>, ProtocolError> {
        Ok(self
            .repositories
            .iter()
            .map(|served| served.repository_data())
            .collect())
    }

    async fn metadata_get(&self, id: RepositoryId) -> Result<Hash, ProtocolError> {
        self.repository(id)
            .map(|served| served.metadata)
            .ok_or_else(|| NotFound.into())
    }

    async fn metadata_set(
        &self,
        _: RepositoryId,
        _: Hash,
        _: Hash,
    ) -> Result<MetadataSetResult, ProtocolError> {
        Err(not_served())
    }

    async fn scope_create(
        &self,
        _: RepositoryId,
        _: ScopeId,
        _: &str,
    ) -> Result<Scope, ScopeRequestError> {
        Err(not_served().into())
    }

    async fn scope_get(
        &self,
        _: RepositoryId,
        _: ScopeQuery<'_>,
    ) -> Result<Scope, ScopeRequestError> {
        Err(not_served().into())
    }

    async fn scope_get_counted(
        &self,
        _: RepositoryId,
        _: ScopeQuery<'_>,
    ) -> Result<ScopeLookup, ScopeRequestError> {
        Err(not_served().into())
    }

    async fn scope_rename(
        &self,
        _: RepositoryId,
        _: ScopeId,
        _: &str,
    ) -> Result<Scope, ScopeRequestError> {
        Err(not_served().into())
    }

    async fn scope_archive(&self, _: RepositoryId, _: ScopeId) -> Result<Scope, ScopeRequestError> {
        Err(not_served().into())
    }

    async fn scope_purge(&self, _: RepositoryId, _: ScopeId) -> Result<(), ScopeRequestError> {
        Err(not_served().into())
    }
}

#[async_trait]
impl Revision for ServedRepository {
    async fn branch_create(
        &self,
        _: BranchId,
        _: &str,
        _: &str,
        _: &str,
        _: &[BranchPoint],
        _: Option<ScopeId>,
    ) -> Result<BranchRecord, lore_transport::BranchCreateError> {
        Err(not_served().into())
    }

    async fn branch_delete(&self, _: BranchId) -> Result<(), ProtocolError> {
        Err(not_served())
    }

    async fn branch_query(
        &self,
        id: Option<BranchId>,
        name: Option<&str>,
    ) -> Result<BranchQueryResponse, ProtocolError> {
        if self.unreachable(id, name) {
            return Err(Disconnected.into());
        }
        self.branch(id, name).await
    }

    async fn branch_push(
        &self,
        _: BranchId,
        _: Hash,
        _: bool,
        _: bool,
    ) -> Result<BranchPushResponse, BranchPushError> {
        Err(not_served().into())
    }

    async fn branch_list(
        &self,
        _: Option<&str>,
        _: bool,
    ) -> Result<BranchListResponse, ProtocolError> {
        Err(not_served())
    }

    async fn revision_list(
        &self,
        start: RevisionListStart,
    ) -> Result<RevisionListResponse, ProtocolError> {
        let (mut items, mut revision) = match start {
            RevisionListStart::Signature(revision) => (Vec::new(), revision),
            RevisionListStart::Identifier(RevisionListIdentifier { branch, number }) => {
                let (item, parent) = self.numbered(branch, number).await?;
                (vec![item], parent)
            }
        };
        while !revision.is_zero() && items.len() < LISTED_PER_PAGE {
            let (item, parent) = self.listed(revision).await?;
            items.push(item);
            revision = parent;
        }
        Ok(RevisionListResponse {
            items,
            next_revision: revision,
            previous_revision: Hash::default(),
        })
    }

    async fn branch_metadata_get(&self, branch: BranchId) -> Result<Hash, ProtocolError> {
        Ok(self.branch(Some(branch), None).await?.metadata)
    }

    async fn branch_metadata_set(
        &self,
        _: BranchId,
        _: Hash,
        _: Hash,
    ) -> Result<MetadataSetResult, ProtocolError> {
        Err(not_served())
    }
}

#[async_trait]
impl Storage for Served {
    async fn session_start(&self, partition: Partition, _: &str) -> Result<u32, ProtocolError> {
        let index = if partition.is_zero() {
            0
        } else {
            self.repositories
                .iter()
                .position(|served| served.id == partition)
                .ok_or_else(|| ProtocolError::from(NotFound))?
        };
        Ok(u32::try_from(index).expect("a few repositories"))
    }

    async fn session_stop(&self, _: u32) -> Result<(), ProtocolError> {
        Ok(())
    }

    async fn get(
        &self,
        session: u32,
        address: &Address,
    ) -> Result<(Fragment, Bytes), ProtocolError> {
        self.session(session)?.serve(*address).await
    }

    async fn put(
        &self,
        _: u32,
        _: Address,
        _: Fragment,
        _: Option<Bytes>,
    ) -> Result<(), ProtocolError> {
        Ok(())
    }

    async fn query(&self, session: u32, addresses: &[Address]) -> Result<Bytes, ProtocolError> {
        self.session(session)?.holds(addresses).await
    }

    async fn verify(&self, _: u32, _: &Address, _: bool) -> Result<VerifyResult, ProtocolError> {
        Err(not_served())
    }

    async fn copy(
        &self,
        _: u32,
        _: Partition,
        _: Address,
        _: Context,
    ) -> Result<(), ProtocolError> {
        Err(not_served())
    }

    async fn mutable_load(&self, _: u32, _: &Hash, _: KeyType) -> Result<Hash, ProtocolError> {
        Err(NotFound.into())
    }
}
