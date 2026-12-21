// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Tests of the connector that opens a gRPC channel's TCP connections with zero linger.

#[path = "../../support/channel_close.rs"]
mod channel_close;

use std::net::SocketAddr;
use std::time::Duration;

use lore_proto::lore::model::v1 as model;
use lore_proto::lore::revision::v1 as proto;
use lore_proto::lore::revision::v1::revision_service_client::RevisionServiceClient;
use lore_proto::lore::revision::v1::revision_service_server::RevisionServiceServer;
use lore_transport::grpc::tcp::ZeroLingerConnector;
use lore_transport::test_util::revision_server::ScriptedRevisionServer;
use lore_transport::tls::SelfSignedCert;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tonic::service::Routes;
use tonic::transport::Certificate;
use tonic::transport::ClientTlsConfig;
use tonic::transport::Endpoint;
use tonic::transport::Identity;
use tonic::transport::ServerTlsConfig;
use tonic::transport::server::TcpIncoming;
use tower::Service;

use self::channel_close::assert_reset;
use self::channel_close::read_after_the_channel_closes;
use self::channel_close::read_after_the_runtime_drops;

/// How long a test waits for a connection to end.
const PATIENCE: Duration = Duration::from_secs(10);

/// A channel over the connector ends its connection with a reset when the runtime it ran on drops
/// it, as at the exit of a process.
#[test]
fn a_channel_over_the_connector_resets_its_connection_when_its_runtime_drops() {
    let read = read_after_the_runtime_drops(|endpoint| async move {
        endpoint
            .connect_with_connector(ZeroLingerConnector::new(&endpoint))
            .await
    });

    assert_reset(read);
}

/// A channel over the connector ends its connection with a reset when it is dropped and HTTP/2
/// ends the connection, which calls the connection's shutdown first.
#[test]
fn a_channel_over_the_connector_resets_its_connection_when_it_closes() {
    let read = read_after_the_channel_closes(|endpoint| async move {
        endpoint
            .connect_with_connector(ZeroLingerConnector::new(&endpoint))
            .await
    });

    assert_reset(read);
}

/// Each connection the connector opens has zero linger, and the no-delay and keep-alive settings
/// of the channel's endpoint.
#[tokio::test]
async fn the_connector_opens_connections_with_zero_linger_and_the_endpoints_settings() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback listener");
    let address = listener.local_addr().expect("the listener's address");

    for (nodelay, keepalive) in [(true, None), (false, Some(Duration::from_secs(30)))] {
        let endpoint = Endpoint::from_shared(format!("http://{address}"))
            .expect("an endpoint")
            .tcp_nodelay(nodelay)
            .tcp_keepalive(keepalive);
        let mut connector = ZeroLingerConnector::new(&endpoint);
        std::future::poll_fn(|cx| connector.poll_ready(cx))
            .await
            .expect("the connector is ready");
        let connection = connector
            .call(endpoint.uri().clone())
            .await
            .expect("the connector connects");

        let socket = socket2::SockRef::from(&connection.inner().0);
        assert_eq!(socket.linger().expect("SO_LINGER"), Some(Duration::ZERO));
        assert_eq!(socket.tcp_nodelay().expect("TCP_NODELAY"), nodelay);
        assert_eq!(
            socket.keepalive().expect("SO_KEEPALIVE"),
            keepalive.is_some()
        );
    }
}

/// A channel over the connector carries a call to a server and its answer.
#[tokio::test]
async fn a_channel_over_the_connector_carries_a_call() {
    let branch = model::Branch {
        name: "main".to_string(),
        ..Default::default()
    };
    let server = ScriptedRevisionServer::new(branch.clone());
    let address =
        super::serve_on_loopback(Routes::new(RevisionServiceServer::from_arc(server.clone())))
            .await;
    let endpoint = Endpoint::from_shared(format!("http://{address}")).expect("an endpoint");

    let (_, answer) = branch_get_over_the_connector(endpoint).await;

    assert_eq!(answer.branch, Some(branch));
    assert_eq!(server.gets(), 1);
}

/// A channel over the connector to an `https` endpoint runs TLS on the connection, with the
/// endpoint's TLS settings, and carries a call.
#[tokio::test]
async fn a_tls_channel_over_the_connector_carries_a_call() {
    let branch = model::Branch {
        name: "main".to_string(),
        ..Default::default()
    };
    let server = ScriptedRevisionServer::new(branch.clone());
    let (serving, certificate) = serve_over_tls(server.clone());

    let (_, answer) =
        branch_get_over_the_connector(tls_endpoint(serving.address, &certificate)).await;

    assert_eq!(answer.branch, Some(branch));
    assert_eq!(server.gets(), 1);
    serving.stop().await;
}

/// A TLS channel over the connector ends its connection with a reset when it is dropped and HTTP/2
/// ends the connection, after TLS has sent its closing alert.
#[tokio::test]
async fn a_tls_channel_over_the_connector_resets_its_connection_when_it_closes() {
    let (serving, certificate) =
        serve_over_tls(ScriptedRevisionServer::new(model::Branch::default()));
    let (address, forwarder) = forwarding_to(serving.address).await;
    let (channel, _) = branch_get_over_the_connector(tls_endpoint(address, &certificate)).await;

    drop(channel);

    assert_reset(client_end(forwarder).await);
    serving.stop().await;
}

/// A channel over the connector ends its connection with a reset when the server ends the
/// connection first, with its own GOAWAY and FIN.
#[tokio::test]
async fn a_channel_over_the_connector_resets_its_connection_when_the_server_closes_first() {
    let serving = Serving::start(
        tonic::transport::Server::builder(),
        ScriptedRevisionServer::new(model::Branch::default()),
    );
    let (address, forwarder) = forwarding_to(serving.address).await;
    let endpoint = Endpoint::from_shared(format!("http://{address}")).expect("an endpoint");
    let (channel, _) = branch_get_over_the_connector(endpoint).await;

    serving.stop().await;

    assert_reset(client_end(forwarder).await);
    drop(channel);
}

/// A channel to `endpoint` that the connector connects, and the answer to a branch get sent over
/// it.
async fn branch_get_over_the_connector(
    endpoint: Endpoint,
) -> (tonic::transport::Channel, proto::BranchGetResponse) {
    let channel = endpoint
        .connect_with_connector(ZeroLingerConnector::new(&endpoint))
        .await
        .expect("the channel connects");
    let answer = RevisionServiceClient::new(channel.clone())
        .branch_get(proto::BranchGetRequest::default())
        .await
        .expect("the server answers the call")
        .into_inner();
    (channel, answer)
}

/// A server a test runs on a loopback listener until it stops it with [`Serving::stop`].
struct Serving {
    address: SocketAddr,
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
}

impl Serving {
    /// Serves `server` through `builder` on a loopback listener of its own.
    fn start(
        mut builder: tonic::transport::Server,
        server: std::sync::Arc<ScriptedRevisionServer>,
    ) -> Self {
        let incoming = TcpIncoming::bind("127.0.0.1:0".parse().expect("the loopback address"))
            .expect("bind a loopback listener");
        let address = incoming.local_addr().expect("the listener's address");
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = lore_base::lore_spawn!(
            builder
                .add_service(RevisionServiceServer::from_arc(server))
                .serve_with_incoming_shutdown(incoming, async {
                    let _ = stopped.await;
                })
        );
        Self {
            address,
            stop,
            task,
        }
    }

    /// Shuts the server down gracefully, which ends each connection with its GOAWAY and FIN, and
    /// joins its task.
    async fn stop(self) {
        let _ = self.stop.send(());
        tokio::time::timeout(PATIENCE, self.task)
            .await
            .expect("the server stops in time")
            .expect("the server's task")
            .expect("the server stops cleanly");
    }
}

/// Serves `server` over TLS, with a certificate for `localhost` of its own. Returns the server and
/// the certificate.
fn serve_over_tls(server: std::sync::Arc<ScriptedRevisionServer>) -> (Serving, SelfSignedCert) {
    let certificate = lore_transport::tls::generate_self_signed(vec!["localhost".to_string()])
        .expect("a certificate");
    let builder = tonic::transport::Server::builder()
        .tls_config(ServerTlsConfig::new().identity(Identity::from_pem(
            &certificate.cert_pem,
            &certificate.key_pem,
        )))
        .expect("the server's TLS settings");
    (Serving::start(builder, server), certificate)
}

/// An `https` endpoint for `address` that trusts `certificate` for `localhost`.
fn tls_endpoint(address: SocketAddr, certificate: &SelfSignedCert) -> Endpoint {
    Endpoint::from_shared(format!("https://{address}"))
        .expect("an endpoint")
        .tls_config(
            ClientTlsConfig::new()
                .ca_certificate(Certificate::from_pem(&certificate.cert_pem))
                .domain_name("localhost"),
        )
        .expect("the client's TLS settings")
}

/// A loopback listener that forwards its first connection to `backend`, and passes on the backend's
/// end of the stream to the client, in a task the test joins with [`client_end`]. Returns the
/// listener's address and the task, which ends once both sides of the connection have ended.
async fn forwarding_to(
    backend: SocketAddr,
) -> (SocketAddr, tokio::task::JoinHandle<std::io::Result<u64>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback listener");
    let address = listener.local_addr().expect("the listener's address");
    let forwarder = lore_base::lore_spawn!(async move {
        let (inbound, _) = listener
            .accept()
            .await
            .expect("the listener accepts the connection");
        let outbound = tokio::net::TcpStream::connect(backend)
            .await
            .expect("reach the backend");
        let (mut from_client, mut to_client) = inbound.into_split();
        let (mut from_backend, to_backend) = outbound.into_split();
        let client_side = async move {
            let mut to_backend = to_backend;
            forward_until_the_client_ends(&mut from_client, &mut to_backend).await
        };
        let backend_side = async move {
            let _ = tokio::io::copy(&mut from_backend, &mut to_client).await;
            let _ = to_client.shutdown().await;
        };
        tokio::join!(client_side, backend_side).0
    });
    (address, forwarder)
}

/// How the client's side of the connection `forwarder` forwards ended, as
/// [`forward_until_the_client_ends`] answers it, once both sides have ended.
async fn client_end(
    forwarder: tokio::task::JoinHandle<std::io::Result<u64>>,
) -> std::io::Result<u64> {
    tokio::time::timeout(PATIENCE, forwarder)
        .await
        .expect("the connection ends in time")
        .expect("the forwarder's task")
}

/// Forwards what `from_client` reads to `to_backend` until the client's side ends, and answers
/// how it ended: the bytes read where the client ended its stream, or the error its read ended
/// with. Once a write to the backend fails, goes on reading without forwarding, so that only the
/// client's side decides the answer.
async fn forward_until_the_client_ends(
    from_client: &mut tokio::net::tcp::OwnedReadHalf,
    to_backend: &mut tokio::net::tcp::OwnedWriteHalf,
) -> std::io::Result<u64> {
    let mut buffer = vec![0; 16 * 1024];
    let mut read_in_all = 0u64;
    let mut backend_open = true;
    loop {
        let read = from_client.read(&mut buffer).await?;
        if read == 0 {
            return Ok(read_in_all);
        }
        read_in_all += read as u64;
        if backend_open && to_backend.write_all(&buffer[..read]).await.is_err() {
            backend_open = false;
        }
    }
}
