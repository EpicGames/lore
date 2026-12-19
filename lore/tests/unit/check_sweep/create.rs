// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The sweeps of repository create, over a remote whose repository service a gRPC server of this
//! process answers.
//!
//! A create takes a cancel before it removes the Lore directory it forces over, and before its
//! request to the remote, or, offline, its first write. After each stop it left no instance and
//! asked the remote for nothing, or, stopped before the removal, left the instance it forced over
//! as it was. The process carries on: the create made again on the same path with no token
//! succeeds, and a status of the instance it makes succeeds.

use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use bytes::Bytes;
use lore_base::cancellation::test_util::end_sweep;
use lore_base::cancellation::test_util::start_sweep;
use lore_base::cancellation::test_util::start_sweep_at;
use lore_base::error::Cancelled;
use lore_base::error::Disconnected;
use lore_base::test_util::TempDir;
use lore_base::types::Partition;
use lore_base::types::RepositoryId;
use lore_error_set::FfiError;
use lore_proto::lore::repository::v1 as repository_v1;
use lore_proto::lore::repository::v1::repository_service_server::RepositoryService;
use lore_proto::lore::repository::v1::repository_service_server::RepositoryServiceServer;
use lore_revision::interface::LoreGlobalArgs;
use lore_transport::Admin;
use lore_transport::Connection;
use lore_transport::Environment;
use lore_transport::Lock;
use lore_transport::Protocol;
use lore_transport::ProtocolError;
use lore_transport::Repository;
use lore_transport::Revision;
use lore_transport::Storage;
use lore_transport::SuppliedCredentials;
use lore_transport::auth::AuthEndpoint;
use lore_transport::quic::client::CongestionAlgorithm;
use lore_transport::test_util::held_protocol::Unauthenticated;
use lore_transport::test_util::held_protocol::register_scheme;
use tonic::Request;
use tonic::Response;
use tonic::Status;

use super::HeldService;
use super::assert_completed_once;
use super::by_file;
use super::clone::create_args;
use super::clone::run_target;
use super::distinct_sites;
use super::instance_file;
use super::stop_once_at_each;
use crate::call::test_support::recording_callback;

/// A repository service that answers each create with the repository it names, and records the
/// name. Where [`Self::throttle_first_create`] names a token, it answers the first create with
/// `RESOURCE_EXHAUSTED`, which the client waits out and sends again, after it cancels that token,
/// so the call that sent the create is cancelled once its request is in. It serves no other
/// request.
#[derive(Default)]
struct Creating {
    created: Mutex<Vec<String>>,
    throttled: AtomicU32,
    /// The gate each connect of the service passes.
    connects: HeldService,
}

impl Creating {
    /// The names of the repositories created, in order.
    fn created(&self) -> Vec<String> {
        self.created.lock().unwrap().clone()
    }

    /// Has the first create cancel `token` and answer `RESOURCE_EXHAUSTED`.
    fn throttle_first_create(&self, token: u32) {
        self.throttled.store(token, Ordering::SeqCst);
    }
}

/// The refusal of a request [`Creating`] does not serve.
fn not_served() -> Status {
    Status::unimplemented("the test's repository service serves creates only")
}

/// The gRPC service of a [`Creating`].
struct CreatingServer(Arc<Creating>);

#[async_trait]
impl RepositoryService for CreatingServer {
    async fn repository_create(
        &self,
        request: Request<repository_v1::RepositoryCreateRequest>,
    ) -> Result<Response<repository_v1::RepositoryCreateResponse>, Status> {
        let request = request.into_inner();
        let token = self.0.throttled.swap(0, Ordering::SeqCst);
        if token != 0 {
            lore::interface::lore_cancel(token);
            return Err(Status::resource_exhausted("the first create is throttled"));
        }
        self.0.created.lock().unwrap().push(request.name.clone());
        Ok(Response::new(repository_v1::RepositoryCreateResponse {
            repository: Some(lore_proto::lore::model::v1::Repository {
                id: request.id,
                name: request.name,
                metadata: Bytes::from(vec![0; 32]),
                ..Default::default()
            }),
        }))
    }

    async fn repository_delete(
        &self,
        _: Request<repository_v1::RepositoryDeleteRequest>,
    ) -> Result<Response<repository_v1::RepositoryDeleteResponse>, Status> {
        Err(not_served())
    }

    async fn repository_rename(
        &self,
        _: Request<repository_v1::RepositoryRenameRequest>,
    ) -> Result<Response<repository_v1::RepositoryRenameResponse>, Status> {
        Err(not_served())
    }

    async fn repository_get(
        &self,
        _: Request<repository_v1::RepositoryGetRequest>,
    ) -> Result<Response<repository_v1::RepositoryGetResponse>, Status> {
        Err(not_served())
    }

    type RepositoryListStream =
        tokio_stream::Empty<Result<repository_v1::RepositoryListResponse, Status>>;

    async fn repository_list(
        &self,
        _: Request<repository_v1::RepositoryListRequest>,
    ) -> Result<Response<Self::RepositoryListStream>, Status> {
        Err(not_served())
    }

    async fn repository_metadata_get(
        &self,
        _: Request<repository_v1::RepositoryMetadataGetRequest>,
    ) -> Result<Response<repository_v1::RepositoryMetadataGetResponse>, Status> {
        Err(not_served())
    }

    async fn repository_metadata_set(
        &self,
        _: Request<repository_v1::RepositoryMetadataSetRequest>,
    ) -> Result<Response<repository_v1::RepositoryMetadataSetResponse>, Status> {
        Err(not_served())
    }

    async fn scope_create(
        &self,
        _: Request<repository_v1::ScopeCreateRequest>,
    ) -> Result<Response<repository_v1::ScopeCreateResponse>, Status> {
        Err(not_served())
    }

    async fn scope_get(
        &self,
        _: Request<repository_v1::ScopeGetRequest>,
    ) -> Result<Response<repository_v1::ScopeGetResponse>, Status> {
        Err(not_served())
    }

    async fn scope_rename(
        &self,
        _: Request<repository_v1::ScopeRenameRequest>,
    ) -> Result<Response<repository_v1::ScopeRenameResponse>, Status> {
        Err(not_served())
    }

    async fn scope_archive(
        &self,
        _: Request<repository_v1::ScopeArchiveRequest>,
    ) -> Result<Response<repository_v1::ScopeArchiveResponse>, Status> {
        Err(not_served())
    }

    async fn scope_purge(
        &self,
        _: Request<repository_v1::ScopePurgeRequest>,
    ) -> Result<Response<repository_v1::ScopePurgeResponse>, Status> {
        Err(not_served())
    }
}

/// A protocol whose server advertises no authentication and answers its repository service with
/// `repository`, once the connect passes the gate of `creating`, refusing the caller every other
/// service.
struct CreatingProtocol {
    repository: Arc<dyn Repository>,
    creating: Arc<Creating>,
}

#[async_trait]
impl Protocol for CreatingProtocol {
    async fn storage(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        _: Partition,
        _: usize,
        _: &Arc<SuppliedCredentials>,
        _: CongestionAlgorithm,
    ) -> Result<Arc<dyn Storage>, ProtocolError> {
        Err(Disconnected.into())
    }

    async fn revision(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        _: RepositoryId,
        _: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<dyn Revision>, ProtocolError> {
        Err(Disconnected.into())
    }

    async fn repository(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        _: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<dyn Repository>, ProtocolError> {
        self.creating.connects.pass().await;
        Ok(self.repository.clone())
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

/// The URL of a repository named `created` on a remote whose repository service is a gRPC server
/// of this process answering as [`Creating`] does, under a scheme of its own, and that service.
async fn creating_remote() -> (String, Arc<Creating>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback listener");
    let address = listener.local_addr().expect("the listener's address");
    let creating = Arc::new(Creating::default());
    lore_base::lore_spawn!(
        tonic::transport::Server::builder()
            .add_service(RepositoryServiceServer::new(CreatingServer(
                creating.clone()
            )))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
    );
    let connection =
        lore_transport::grpc::connect(Weak::new(), &format!("http://{address}"), false)
            .await
            .expect("connect to the repository server");
    let repository = lore_transport::grpc::repository_client(
        connection,
        &AuthEndpoint::none(),
        "",
        &Arc::new(SuppliedCredentials::default()),
    )
    .await
    .expect("the repository client");
    let scheme = register_scheme(Arc::new(CreatingProtocol {
        repository,
        creating: creating.clone(),
    }));
    (format!("{scheme}://remote.invalid/created"), creating)
}

/// Creates the repository at `url` in `target`, forcing where `force`, carrying `token`, and
/// answers the status with the events the call delivered.
async fn create_with(target: &Path, url: &str, token: u32, force: bool) -> (i32, super::Recorded) {
    let (events, callback) = recording_callback();
    let status = lore::repository::create(
        LoreGlobalArgs {
            repository_path: target.display().to_string().into(),
            cancel_token: token,
            force: u8::from(force),
            ..LoreGlobalArgs::default()
        },
        create_args(url),
        callback,
    )
    .await;
    (status, events)
}

/// Asserts that a status of the instance at `root`, offline, succeeds.
async fn assert_opens(root: &Path) {
    let status = lore::repository::status(
        super::globals_at(root),
        lore::repository::LoreRepositoryStatusArgs {
            staged: 0,
            scan: 0,
            check_dirty: 0,
            reset: 0,
            sync_point: 0,
            revision_only: 0,
            count: 0,
            paths: lore::interface::LoreArray::default(),
        },
        None,
    )
    .await;
    assert_eq!(
        status,
        0,
        "the status of the instance at {}",
        root.display()
    );
}

/// Sweeps a create of the repository at `url`, whose remote answers as `creating` does: creates
/// once with no token, so the connection to the remote is established and the count holds no wait
/// for it, counts its checks run to its end, then stops it once at each site they lie at, each run
/// into a target of its own under `root`, a copy of the instance at `over` where given, which it
/// forces over. After each stop it asserts what the create left and carries on.
async fn sweep_create(
    root: &Path,
    url: &str,
    creating: &Creating,
    over: Option<&Path>,
    checks: &[(&str, usize)],
) {
    let force = over.is_some();
    let (status, _events) = create_with(&root.join("connected"), url, 0, false).await;
    assert_eq!(status, 0, "the create that connects to the remote");
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");

    let target = run_target(root, over, 0);
    let counting = start_sweep(&within, 0);
    let (status, events) = create_with(&target, url, token, force).await;
    end_sweep(&counting);
    assert_completed_once(&events, status);
    assert_eq!(status, 0, "the counted create succeeds");
    assert_opens(&target).await;
    let counted = counting.sites();
    assert_eq!(
        by_file(&counted),
        checks
            .iter()
            .map(|&(file, count)| (file.to_string(), count))
            .collect(),
        "the create checks where it is documented to"
    );
    let sites = distinct_sites(&counted);

    let mut run = 0;
    stop_once_at_each(&sites, async |location| {
        run += 1;
        let target = run_target(root, over, run);
        let before = instance_file(&target);
        let created = creating.created().len();
        let sweep = start_sweep_at(&within, location);
        let (status, events) = create_with(&target, url, token, force).await;
        end_sweep(&sweep);
        assert_completed_once(&events, status);
        let Some(site) = sweep.stopped_at() else {
            assert_eq!(status, 0, "a create not stopped reports its own status");
            return None;
        };
        assert_eq!(status, Cancelled.ffi_code(), "stopped at {site}");
        assert_eq!(
            creating.created().len(),
            created,
            "a stopped create asks the remote for nothing"
        );
        let left = instance_file(&target);
        assert!(
            left.is_none() || left == before,
            "a stopped create leaves no instance or the one it forced over"
        );
        let (status, _events) = create_with(&target, url, 0, true).await;
        assert_eq!(status, 0, "the create made again on the same path");
        assert_opens(&target).await;
        Some(site.to_string())
    })
    .await;
    lore::cancel::destroy(token);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_create_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-create-");
    let (url, creating) = creating_remote().await;
    sweep_create(
        root.path(),
        &url,
        &creating,
        None,
        &[("lore-revision/src/repository/create.rs", 1)],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sweep_stops_a_create_forced_over_an_instance_at_each_of_its_checks() {
    let root = TempDir::new("lore-check-sweep-create-forced-");
    let (url, creating) = creating_remote().await;
    let over = root.path().join("over");
    let (status, _events) = create_with(&over, &url, 0, false).await;
    assert_eq!(status, 0, "the create forced over");
    sweep_create(
        root.path(),
        &url,
        &creating,
        Some(&over),
        &[("lore-revision/src/repository/create.rs", 2)],
    )
    .await;
}

/// A create whose call is cancelled once its request to the remote is in, while it waits to send
/// the request again after the remote throttled it, sends it again and creates the instance.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_create_cancelled_after_its_request_was_sent_creates_the_instance() {
    let root = TempDir::new("lore-check-sweep-create-sent-");
    let (url, creating) = creating_remote().await;
    let token = lore::cancel::create();
    creating.throttle_first_create(token);
    let target = root.path().join("created");

    let (status, events) = create_with(&target, &url, token, false).await;

    assert!(
        lore::cancel::find(token).is_some_and(|cancellation| cancellation.is_cancelled()),
        "the token is cancelled"
    );
    lore::cancel::destroy(token);
    assert_completed_once(&events, status);
    assert_eq!(status, 0, "the create succeeds");
    assert_eq!(creating.created(), ["created"], "the remote created it");
    assert_opens(&target).await;
}

/// A create offline checks once, before its first write; stopped there it leaves no instance, and
/// the create made again on the same path with no token succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_offline_create_stopped_before_its_first_write_leaves_no_instance() {
    let root = TempDir::new("lore-check-sweep-create-offline-");
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let create_offline = async |target: &Path, token: u32| {
        let (events, callback) = recording_callback();
        let status = lore::repository::create(
            super::globals_with_token(target, token),
            create_args("offline"),
            callback,
        )
        .await;
        assert_completed_once(&events, status);
        status
    };

    let counting = start_sweep(&within, 0);
    let status = create_offline(&root.path().join("counted"), token).await;
    end_sweep(&counting);
    assert_eq!(status, 0, "the counted create succeeds");
    let counted = counting.sites();
    assert_eq!(
        by_file(&counted),
        [("lore-revision/src/repository/create.rs".to_owned(), 1)].into(),
        "the create checks before its first write"
    );

    let target = root.path().join("stopped");
    let sweep = start_sweep_at(&within, counted[0]);
    let status = create_offline(&target, token).await;
    end_sweep(&sweep);
    lore::cancel::destroy(token);
    assert_eq!(status, Cancelled.ffi_code());
    assert_eq!(
        instance_file(&target),
        None,
        "the stopped create leaves no instance"
    );
    assert_eq!(
        create_offline(&target, 0).await,
        0,
        "the create made again on the same path"
    );
    assert_opens(&target).await;
}

/// A create waiting for the connection to the remote stops at a cancel, leaves no instance and asks
/// the remote for nothing; the same create on a remote that answers then succeeds on that path.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_create_waiting_for_the_connection_to_the_remote_stops_at_a_cancel() {
    let root = TempDir::new("lore-check-sweep-create-connect-");
    let (url, creating) = creating_remote().await;
    let held =
        Arc::new(lore_transport::test_util::held_protocol::HeldProtocol::holding_environment());
    let scheme = register_scheme(held.clone());
    let target = root.path().join("created");
    let token = lore::cancel::create();
    let queued = super::Queued::sweep(token);
    let (events, callback) = recording_callback();
    let globals = LoreGlobalArgs {
        repository_path: target.display().to_string().into(),
        cancel_token: token,
        ..LoreGlobalArgs::default()
    };
    let cancelled = lore_base::lore_spawn!(lore::repository::create(
        globals,
        create_args(&format!("{scheme}://remote.invalid/created")),
        callback,
    ));
    queued.waiting().await;
    assert!(queued.cancel().ends_with("lore-revision/src/protocol.rs"));
    assert_eq!(
        super::within_ten_seconds(cancelled).await,
        Cancelled.ffi_code()
    );
    assert_completed_once(&events, Cancelled.ffi_code());
    held.release();
    lore::cancel::destroy(token);
    assert_eq!(
        instance_file(&target),
        None,
        "the stopped create leaves no instance"
    );
    assert!(creating.created().is_empty(), "the remote created nothing");

    let (status, _events) = create_with(&target, &url, 0, false).await;
    assert_eq!(status, 0, "the create on a remote that answers");
    assert_opens(&target).await;
}

/// A create waiting for the remote's repository service stops at a cancel, leaves no instance and
/// asks the remote for nothing; once the remote serves the service, the same create succeeds on
/// that path.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_create_waiting_for_the_remote_s_repository_service_stops_at_a_cancel() {
    let root = TempDir::new("lore-check-sweep-create-repository-service-");
    let (url, creating) = creating_remote().await;
    let held = creating.connects.hold();
    let target = root.path().join("created");
    let token = lore::cancel::create();
    let counting = start_sweep(&lore::cancel::find(token).expect("the token exists"), 0);
    let (events, callback) = recording_callback();
    let globals = LoreGlobalArgs {
        repository_path: target.display().to_string().into(),
        cancel_token: token,
        ..LoreGlobalArgs::default()
    };
    let cancelled = lore_base::lore_spawn!(lore::repository::create(
        globals,
        create_args(&url),
        callback
    ));
    assert!(
        super::reaches(&counting, "lore-revision/src/repository/create.rs").await,
        "the create waits for the repository service"
    );
    lore::interface::lore_cancel(token);
    assert_eq!(
        super::within_ten_seconds(cancelled).await,
        Cancelled.ffi_code()
    );
    end_sweep(&counting);
    assert_completed_once(&events, Cancelled.ffi_code());
    lore::cancel::destroy(token);
    assert_eq!(
        instance_file(&target),
        None,
        "the stopped create leaves no instance"
    );
    assert!(creating.created().is_empty(), "the remote created nothing");

    drop(held);
    let (status, _events) = create_with(&target, &url, 0, false).await;
    assert_eq!(
        status, 0,
        "the create once the remote serves its repository service"
    );
    assert_eq!(creating.created(), ["created"]);
    assert_opens(&target).await;
}

/// A create that makes a virtual instance takes no cancel: run in this process, where no mount is
/// served, it fails as it sets the instance up, before which no check or wait of its call is
/// counted, and reports its own failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_create_that_makes_a_virtual_instance_takes_no_cancel() {
    let root = TempDir::new("lore-check-sweep-create-virtual-");
    let (url, _creating) = creating_remote().await;
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    let status = lore::repository::create_local(
        LoreGlobalArgs {
            repository_path: root.path().join("virtual").display().to_string().into(),
            cancel_token: token,
            ..LoreGlobalArgs::default()
        },
        lore::repository::LoreRepositoryCreateArgs {
            vfs: lore::repository::LoreVfsType::Fuse,
            use_shared_store: lore_revision::repository::LoreSharedStoreMode::Enabled,
            shared_store_path: root.path().join("store").display().to_string().into(),
            ..create_args(&url)
        },
        callback,
    )
    .await;
    end_sweep(&counting);
    lore::cancel::destroy(token);

    assert_completed_once(&events, status);
    assert_ne!(status, 0, "no mount is served");
    assert_ne!(status, Cancelled.ffi_code());
    assert!(counting.sites().is_empty(), "{:?}", counting.sites());
}
