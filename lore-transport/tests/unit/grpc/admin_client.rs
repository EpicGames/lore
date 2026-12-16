// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use lore_base::cancellation::Cancellation;
use lore_base::cancellation::test_util::end_sweep;
use lore_base::cancellation::test_util::on_call;
use lore_base::cancellation::test_util::start_sweep;
use lore_base::types::Address;
use lore_base::types::RepositoryId;
use lore_proto::AdminServiceServer;
use lore_transport::auth::AuthEndpoint;
use lore_transport::connection::SuppliedCredentials;
use lore_transport::grpc::GRPCConnection;
use lore_transport::grpc::admin_client;
use tonic::service::Routes;

use crate::quic::storage_service::test_server::wait_until;

/// An admin server that answers its first obliterate with `UNAVAILABLE`, as a lost channel reads,
/// and every later one with success, counting the obliterates it answers.
#[derive(Default)]
struct DisconnectingAdmin {
    answered: AtomicUsize,
}

#[tonic::async_trait]
impl lore_proto::AdminService for DisconnectingAdmin {
    async fn server_info(
        &self,
        _: tonic::Request<lore_proto::rpc::ServerInfoRequest>,
    ) -> Result<tonic::Response<lore_proto::rpc::ServerInfoResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("not served"))
    }

    async fn obliterate(
        &self,
        _: tonic::Request<lore_proto::ObliterateRequest>,
    ) -> Result<tonic::Response<lore_proto::ObliterateResponse>, tonic::Status> {
        match self.answered.fetch_add(1, Ordering::SeqCst) {
            0 => Err(tonic::Status::unavailable("the channel is lost")),
            _ => Ok(tonic::Response::new(lore_proto::ObliterateResponse {})),
        }
    }
}

/// An obliterate whose channel is lost reconnects to its end under a cancel of its call: it waits
/// for the reconnect permit another reconnect holds, makes no wait that gives way to the cancel,
/// and once the permit is handed to it reconnects, sends its request again and is answered. The
/// next request on the client is answered.
#[tokio::test]
async fn a_cancel_leaves_a_reconnect_of_the_admin_client_to_run_to_its_end() {
    let server = Arc::new(DisconnectingAdmin::default());
    let (address, channel) =
        super::serve_logged(Routes::new(AdminServiceServer::from_arc(server.clone()))).await;
    let connection = Arc::new(GRPCConnection::for_test(
        format!("http://{address}")
            .parse()
            .expect("the remote's URL"),
        channel,
    ));
    let admin = admin_client(
        connection.clone(),
        &AuthEndpoint::none(),
        "",
        RepositoryId::default(),
        &Arc::new(SuppliedCredentials::default()),
    )
    .await
    .expect("the admin client");
    let epoch = connection.reconnect_epoch();
    let mut reconnecting = Some(
        connection
            .reconnector
            .acquire()
            .await
            .expect("the reconnect permit"),
    );
    let call = Cancellation::new();
    call.cancel();
    let sweep = start_sweep(&call, 0);
    let obliterated = lore_base::lore_spawn!({
        let (call, admin) = (call.clone(), admin.clone());
        async move { on_call(&call, admin.obliterate(Address::default())).await }
    });
    wait_until(
        || server.answered.load(Ordering::SeqCst) == 1,
        "the request reaches the server",
    )
    .await;

    tokio::time::timeout(Duration::from_secs(10), async {
        while !obliterated.is_finished() {
            drop(reconnecting.take());
            match connection.reconnector.try_acquire() {
                Ok(permit) => reconnecting = Some(permit),
                Err(_) => break,
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the request takes the reconnect permit");
    drop(reconnecting);
    let obliterated = obliterated.await.expect("joins");
    end_sweep(&sweep);

    assert!(obliterated.is_ok(), "{obliterated:?}");
    assert!(sweep.sites().is_empty(), "{:?}", sweep.sites());
    assert_eq!(server.answered.load(Ordering::SeqCst), 2);
    assert_eq!(connection.reconnect_epoch(), epoch + 1);
    assert_eq!(connection.reconnector.available_permits(), 1);
    admin
        .obliterate(Address::default())
        .await
        .expect("the next request");
}
