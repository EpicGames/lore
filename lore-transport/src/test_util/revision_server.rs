// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A revision service that replies to its branch gets, branch listings and revision listings as
//! the test scripts them, and a revision client over it on a loopback listener.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::Weak;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use lore_base::types::RepositoryId;
use lore_proto::lore::model::v1 as model;
use lore_proto::lore::revision::v1 as proto;
use lore_proto::lore::revision::v1::revision_service_server::RevisionService;
use lore_proto::lore::revision::v1::revision_service_server::RevisionServiceServer;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tonic::transport::server::TcpIncoming;

use crate::auth::AuthEndpoint;
use crate::connection::SuppliedCredentials;
use crate::traits::Revision;
use crate::types::RevisionListIdentifier;
use crate::types::RevisionListStart;

/// A reply a [`ScriptedRevisionServer`] gives a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    /// `RESOURCE_EXHAUSTED`, as a remote that asks the client to slow down replies.
    Throttled,
    /// `UNAVAILABLE`, as a remote going away replies.
    Disconnected,
    /// The answer the server holds.
    Answered,
}

/// The replies still to give one kind of request, in order. The last reply is given to every
/// request after it, and an empty script answers.
#[derive(Default)]
struct Script(Mutex<VecDeque<Reply>>);

impl Script {
    /// Replaces the replies with `replies`.
    fn set(&self, replies: impl IntoIterator<Item = Reply>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = replies.into_iter().collect();
    }

    /// The reply to the next request.
    fn next(&self) -> Reply {
        let mut replies = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        match replies.len() {
            0 => Reply::Answered,
            1 => replies[0],
            _ => replies.pop_front().unwrap_or(Reply::Answered),
        }
    }
}

/// `reply` as a failed status, where it is not an answer.
fn failure(reply: Reply) -> Option<Status> {
    match reply {
        Reply::Throttled => Some(Status::resource_exhausted("slow down")),
        Reply::Disconnected => Some(Status::unavailable("going away")),
        Reply::Answered => None,
    }
}

/// A revision service that replies to branch gets, branch listings and revision listings as
/// scripted, by default with an answer: a branch get with [`Self::new`]'s branch, a branch listing
/// with no branches and a revision listing with no revisions, or the answer of the revision service
/// [`Self::answer_revision_listings_from`] names. A revision listing by revision number also
/// replies as its own script gives, after the script of every revision listing. A branch listing
/// that fails replies with a stream that carries the status, as Lore Server does. A branch create
/// answers with the branch. It records each branch create and branch listing request and the
/// revision number of each revision listing by number, and counts the branch gets and revision
/// listings. It answers a read of a branch's metadata `NOT_FOUND`, and every other request
/// `UNIMPLEMENTED`.
pub struct ScriptedRevisionServer {
    branch: model::Branch,
    gets: Script,
    listings: Script,
    revision_listings: Script,
    numbered_revision_listings: Script,
    /// The revision service whose answers answer the revision listings, if any.
    lists: Mutex<Option<Arc<dyn Revision>>>,
    created: Mutex<Vec<proto::BranchCreateRequest>>,
    listed: Mutex<Vec<proto::BranchListRequest>>,
    numbers_listed: Mutex<Vec<u64>>,
    gets_received: AtomicUsize,
    revision_listings_received: AtomicUsize,
}

impl ScriptedRevisionServer {
    /// A server that answers with `branch`.
    pub fn new(branch: model::Branch) -> Arc<Self> {
        Arc::new(Self {
            branch,
            gets: Script::default(),
            listings: Script::default(),
            revision_listings: Script::default(),
            numbered_revision_listings: Script::default(),
            lists: Mutex::default(),
            created: Mutex::default(),
            listed: Mutex::default(),
            numbers_listed: Mutex::default(),
            gets_received: AtomicUsize::new(0),
            revision_listings_received: AtomicUsize::new(0),
        })
    }

    /// Replies to the next branch gets with `replies`, as [`Script`] gives them.
    pub fn script_gets(&self, replies: impl IntoIterator<Item = Reply>) {
        self.gets.set(replies);
    }

    /// Replies to the next branch listings with `replies`, as [`Script`] gives them.
    pub fn script_listings(&self, replies: impl IntoIterator<Item = Reply>) {
        self.listings.set(replies);
    }

    /// Replies to the next revision listings with `replies`, as [`Script`] gives them.
    pub fn script_revision_listings(&self, replies: impl IntoIterator<Item = Reply>) {
        self.revision_listings.set(replies);
    }

    /// Replies to the next revision listings by revision number with `replies`, as [`Script`]
    /// gives them.
    pub fn script_numbered_revision_listings(&self, replies: impl IntoIterator<Item = Reply>) {
        self.numbered_revision_listings.set(replies);
    }

    /// Answers each revision listing with the answer `revision` gives it.
    pub fn answer_revision_listings_from(&self, revision: Arc<dyn Revision>) {
        *self.lists.lock().unwrap_or_else(PoisonError::into_inner) = Some(revision);
    }

    /// The revision numbers the revision listings by revision number asked for, in the order
    /// received.
    pub fn numbers_listed(&self) -> Vec<u64> {
        self.numbers_listed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The branch create requests received.
    pub fn created(&self) -> Vec<proto::BranchCreateRequest> {
        self.created
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The branch listing requests received.
    pub fn listed(&self) -> Vec<proto::BranchListRequest> {
        self.listed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The number of branch get requests received.
    pub fn gets(&self) -> usize {
        self.gets_received.load(Ordering::SeqCst)
    }

    /// The number of revision listing requests received.
    pub fn revision_listings(&self) -> usize {
        self.revision_listings_received.load(Ordering::SeqCst)
    }

    /// A gRPC revision client over the server, served on a loopback listener for the rest of the
    /// test, which its reconnects connect to.
    pub async fn revision(self: &Arc<Self>) -> Arc<dyn Revision> {
        let address = self.serve();
        let connection = crate::grpc::connect(Weak::new(), &format!("http://{address}"), false)
            .await
            .expect("connect to the revision server");
        crate::grpc::revision_client(
            connection,
            &AuthEndpoint::none(),
            "",
            RepositoryId::default(),
            &Arc::new(SuppliedCredentials::default()),
        )
        .await
        .expect("the revision client")
    }

    /// Serves the server on a loopback listener for the rest of the test, in a task of the process
    /// rather than of a call, and returns its address.
    fn serve(self: &Arc<Self>) -> SocketAddr {
        let incoming = TcpIncoming::bind("127.0.0.1:0".parse().expect("the loopback address"))
            .expect("bind a loopback listener");
        let address = incoming.local_addr().expect("the listener's address");
        lore_base::lore_spawn_nocontext!(
            tonic::transport::Server::builder()
                .add_service(RevisionServiceServer::from_arc(self.clone()))
                .serve_with_incoming(incoming)
        );
        address
    }
}

#[tonic::async_trait]
impl RevisionService for ScriptedRevisionServer {
    async fn branch_create(
        &self,
        request: Request<proto::BranchCreateRequest>,
    ) -> Result<Response<proto::BranchCreateResponse>, Status> {
        self.created
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request.into_inner());
        Ok(Response::new(proto::BranchCreateResponse {
            branch: Some(self.branch.clone()),
        }))
    }

    async fn branch_delete(
        &self,
        _: Request<proto::BranchDeleteRequest>,
    ) -> Result<Response<proto::BranchDeleteResponse>, Status> {
        Err(Status::unimplemented("not served"))
    }

    async fn branch_get(
        &self,
        _: Request<proto::BranchGetRequest>,
    ) -> Result<Response<proto::BranchGetResponse>, Status> {
        self.gets_received.fetch_add(1, Ordering::SeqCst);
        if let Some(status) = failure(self.gets.next()) {
            return Err(status);
        }
        Ok(Response::new(proto::BranchGetResponse {
            branch: Some(self.branch.clone()),
        }))
    }

    type BranchListStream =
        tokio_stream::Iter<std::vec::IntoIter<Result<proto::BranchListResponse, Status>>>;

    async fn branch_list(
        &self,
        request: Request<proto::BranchListRequest>,
    ) -> Result<Response<Self::BranchListStream>, Status> {
        self.listed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request.into_inner());
        let items = failure(self.listings.next())
            .map(Err)
            .into_iter()
            .collect::<Vec<_>>();
        Ok(Response::new(tokio_stream::iter(items)))
    }

    async fn branch_push(
        &self,
        _: Request<proto::BranchPushRequest>,
    ) -> Result<Response<proto::BranchPushResponse>, Status> {
        Err(Status::unimplemented("not served"))
    }

    async fn branch_metadata_get(
        &self,
        _: Request<proto::BranchMetadataGetRequest>,
    ) -> Result<Response<proto::BranchMetadataGetResponse>, Status> {
        Err(Status::not_found("no such branch"))
    }

    async fn branch_metadata_set(
        &self,
        _: Request<proto::BranchMetadataSetRequest>,
    ) -> Result<Response<proto::BranchMetadataSetResponse>, Status> {
        Err(Status::unimplemented("not served"))
    }

    async fn revision_list(
        &self,
        request: Request<proto::RevisionListRequest>,
    ) -> Result<Response<proto::RevisionListResponse>, Status> {
        self.revision_listings_received
            .fetch_add(1, Ordering::SeqCst);
        if let Some(status) = failure(self.revision_listings.next()) {
            return Err(status);
        }
        let start = match request.into_inner().start {
            Some(proto::revision_list_request::Start::Identifier(identifier)) => {
                self.numbers_listed
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(identifier.number);
                if let Some(status) = failure(self.numbered_revision_listings.next()) {
                    return Err(status);
                }
                RevisionListStart::from(RevisionListIdentifier {
                    branch: identifier.branch_id.into(),
                    number: identifier.number,
                })
            }
            Some(proto::revision_list_request::Start::Signature(signature)) => {
                RevisionListStart::Signature(signature.into())
            }
            None => {
                return Err(Status::invalid_argument(
                    "a revision listing names its start",
                ));
            }
        };
        let lists = self
            .lists
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(lists) = lists else {
            return Ok(Response::new(proto::RevisionListResponse::default()));
        };
        let answer = lists
            .revision_list(start)
            .await
            .map_err(|err| Status::not_found(err.to_string()))?;
        Ok(Response::new(proto::RevisionListResponse {
            items: answer
                .items
                .into_iter()
                .map(|item| model::RevisionItem {
                    number: item.number,
                    signature: item.signature.into(),
                    metadata: item.metadata.into(),
                    state: item.state,
                })
                .collect(),
            signature_forward: (!answer.previous_revision.is_zero())
                .then(|| answer.previous_revision.into()),
            signature_backward: (!answer.next_revision.is_zero())
                .then(|| answer.next_revision.into()),
        }))
    }
}
