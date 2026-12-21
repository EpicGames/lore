// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The connections the gRPC servers accept on a listener their caller bound. A test finds the
//! server's end of a connection among the descriptors of the process, which `/dev/fd` lists in full
//! on Linux and macOS.

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::os::fd::FromRawFd;
use std::os::fd::OwnedFd;
use std::os::fd::RawFd;
use std::sync::Arc;
use std::time::Duration;

use lore_revision::environment::EnvironmentConfig;
use lore_server::auth::jwt::TokenVerification;
use lore_server::authnz::repository_authorizer::AllowAllRepositoryAuthorizer;
use lore_server::authnz::repository_catalog::BaselineRepositoryCatalog;
use lore_server::authnz::repository_registry::RepositoryRegistry;
use lore_server::grpc::GrpcInternalServerBuilder;
use lore_server::grpc::revision::v1::branch_list::BranchListReads;
use lore_server::grpc::revision::v1::branch_list::DEFAULT_BRANCH_LIST_CONCURRENCY;
use lore_server::grpc::revision::v1::branch_list::DEFAULT_BRANCH_LIST_SHARE_WINDOW;
use lore_server::grpc::revision::v1::service::RevisionServiceInstrumentProvider;
use lore_server::grpc::server::FeatureSettings;
use lore_server::grpc::server::GrpcServerBuilder;
use lore_server::grpc::server::GrpcTimeouts;
use lore_server::hooks::HookDispatcher;
use lore_server::lock::LockStores;
use lore_server::settings::BaselineAccess;
use tokio::sync::oneshot;

use crate::store::test_support::test_store_create;

/// A connection accepted on a listener the caller bound has `TCP_NODELAY` set, as on the address
/// `serve` binds.
#[tokio::test]
async fn the_server_sets_nodelay_on_a_connection_from_a_bound_listener() {
    let (immutable, mutable, _) = test_store_create().await.expect("creates the stores");
    let catalog = Arc::new(BaselineRepositoryCatalog::new(
        BaselineAccess::Reachable,
        immutable.clone(),
        mutable.clone(),
    ));
    let server = GrpcServerBuilder::new()
        .with_environment(EnvironmentConfig::default())
        .with_feature(
            FeatureSettings::default(),
            BranchListReads::new(
                DEFAULT_BRANCH_LIST_SHARE_WINDOW,
                &RevisionServiceInstrumentProvider,
            )
            .expect("the default window is below the maximum"),
        )
        .with_immutable_store(immutable.clone(), immutable, None)
        .with_mutable_store(mutable)
        .with_lock_stores(LockStores::default())
        .with_notification(
            Arc::new(lore_server::notification::local::NotificationSender::default()),
            None,
        )
        .with_hook_dispatcher(Arc::new(HookDispatcher::empty()))
        .with_tls_config(None, None, None)
        .expect("serves without TLS")
        .with_admin_endpoints(HashMap::new(), vec![])
        .with_http2_config(
            None,
            None,
            GrpcTimeouts {
                request_handler: Duration::from_secs(30),
                authorization: Duration::from_secs(30),
            },
            Default::default(),
            Default::default(),
            None,
        )
        .with_token_verification(
            TokenVerification::Ignore,
            Arc::new(AllowAllRepositoryAuthorizer),
            catalog,
            RepositoryRegistry::Unregistered,
        )
        .expect("verifies no token");

    assert!(
        accepted_connection_nodelay(|listener, stopped| server.serve_with_listener(
            listener,
            async move {
                let _ = stopped.await;
            }
        ))
        .await,
        "the accepted connection has TCP_NODELAY set"
    );
}

/// A connection the internal server accepts on a listener the caller bound has `TCP_NODELAY` set,
/// as on the address `serve` binds.
#[tokio::test]
async fn the_internal_server_sets_nodelay_on_a_connection_from_a_bound_listener() {
    let (immutable, mutable, _) = test_store_create().await.expect("creates the stores");
    let server = GrpcInternalServerBuilder::new()
        .with_components(
            immutable.clone(),
            immutable,
            mutable,
            None,
            Arc::new(lore_server::notification::local::NotificationSender::default()),
            Arc::new(HookDispatcher::empty()),
            RepositoryRegistry::Unregistered,
            None,
            Arc::new(AllowAllRepositoryAuthorizer),
            DEFAULT_BRANCH_LIST_CONCURRENCY,
            BranchListReads::new(
                DEFAULT_BRANCH_LIST_SHARE_WINDOW,
                &RevisionServiceInstrumentProvider,
            )
            .expect("the default window is below the maximum"),
        )
        .expect("the immutable store is local")
        .with_tls_config(None, None, None)
        .expect("serves without TLS")
        .with_http2_config(None, None, Default::default(), Duration::from_secs(30))
        .expect("takes the HTTP/2 settings");

    assert!(
        accepted_connection_nodelay(|listener, stopped| server.serve_with_listener(
            listener,
            async move {
                let _ = stopped.await;
            }
        ))
        .await,
        "the accepted connection has TCP_NODELAY set"
    );
}

/// Has `serve` serve on a loopback listener until it is stopped through the receiver it is
/// passed, connects to it, and returns whether the connection the server accepted has
/// `TCP_NODELAY` set. Reads it once the server has written on the connection: a server without
/// TLS that serves HTTP/2 alone serves a connection, and writes its HTTP/2 settings on it, only
/// after it has set the connection's options.
async fn accepted_connection_nodelay<F>(
    serve: impl FnOnce(std::net::TcpListener, oneshot::Receiver<()>) -> F,
) -> bool
where
    F: Future<Output = anyhow::Result<()>>,
{
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("binds a loopback port");
    let server = listener.local_addr().expect("the listener has an address");
    let (stop, stopped) = oneshot::channel();
    let checked = async move {
        let connection = tokio::net::TcpStream::connect(server)
            .await
            .expect("connects to the server");
        tokio::time::timeout(Duration::from_secs(10), connection.readable())
            .await
            .expect("the server writes on the connection within ten seconds")
            .expect("waits for the connection to be readable");
        let client = connection
            .local_addr()
            .expect("the connection has an address");
        let nodelay = socket_nodelay(server, client).expect("the process holds the server's end");
        drop(connection);
        let _ = stop.send(());
        nodelay
    };
    let (served, nodelay) = tokio::join!(serve(listener, stopped), checked);
    served.expect("serves until it is stopped");
    nodelay
}

/// Whether the socket of this process connected from `local` to `peer` has `TCP_NODELAY` set, or
/// `None` where the process holds no such socket. Reads each descriptor `/dev/fd` lists through a
/// duplicate of it. A number whose descriptor another thread closes in between fails to duplicate,
/// and one reused by then is read as the descriptor it now names. Holding a duplicate keeps a
/// socket open only until it is closed, and closing it leaves the original open: the process takes
/// no POSIX record locks, which a close would release.
fn socket_nodelay(local: SocketAddr, peer: SocketAddr) -> Option<bool> {
    let descriptors = std::fs::read_dir("/dev/fd").expect("lists the process's descriptors");
    for entry in descriptors.flatten() {
        let Ok(fd) = entry.file_name().to_string_lossy().parse::<RawFd>() else {
            continue;
        };
        // SAFETY: `fcntl` reads `fd` as a number alone, and fails where it names no open
        // descriptor.
        let duplicate = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if duplicate < 0 {
            continue;
        }
        // SAFETY: `duplicate` is a descriptor `fcntl` has just opened, which nothing else owns.
        let socket = std::net::TcpStream::from(unsafe { OwnedFd::from_raw_fd(duplicate) });
        if socket.local_addr().ok() == Some(local) && socket.peer_addr().ok() == Some(peer) {
            return Some(socket.nodelay().expect("reads TCP_NODELAY"));
        }
    }
    None
}
