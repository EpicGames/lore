// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::net::SocketAddr;
#[cfg(any(target_os = "linux", target_os = "android"))]
use std::net::UdpSocket;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use async_trait::async_trait;
use bytes::Bytes;
use lore_base::lore_spawn;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Context;
use lore_revision::fragment::generate_random;
use lore_server::protocol::attribute_map::AttributeMap;
use lore_server::protocol::replication_store::get::Get;
use lore_server::protocol::replication_store::header::ReplicationHeader;
use lore_server::quic::ProtocolErrorInfo;
use lore_server::quic::QuicService;
use lore_server::quic::StreamDataHandler;
use lore_server::quic::StreamHandlerFactory;
use lore_server::quic::quinn::QuinnConfigBuilder;
use lore_server::quic::quinn::QuinnServer;
use lore_server::quic::quinn::SocketConnectionIdGenerator;
use lore_server::quic::quinn::build_cert_verifier;
use lore_server::quic::quinn::service_store::ServiceStore;
use lore_server::quic::quinn::service_store::StreamDataHandlerBuilder;
use lore_server::quic::replication_store_service::ReplicationServiceErrorCode;
use lore_server::quic::replication_store_service::client::CommandBehavior;
use lore_server::quic::replication_store_service::client::CommandPermitWait;
use lore_server::quic::replication_store_service::client::ReplicationStoreClient;
use lore_server::quic::replication_store_service::client::ReplicationStoreClientError;
use lore_server::quic::replication_store_service::client::StoreClient;
use lore_server::quic::stream_handler::*;
use lore_server::quic::tests::TEST_PROTOCOL;
use lore_server::quic::tests::TEST_PROTOCOL_V4;
use lore_server::quic::tests::TestHandlerFactory;
use lore_server::quic::tests::server_certs;
use lore_server::quic::tests::test_data_path;
use lore_transport::quic::HELD_OVER_CAP_CLOSE_CODE;
use lore_transport::quic::QuicErrorStatus;
use lore_transport::quic::QuicOpCode;
use lore_transport::quic::QuicServiceError;
use lore_transport::quic::READ_BATCH_CHUNKS;
use lore_transport::quic::chunking::Held;
use lore_transport::quic::client::CertificateSettings;
use lore_transport::quic::client::ClientCerts;
use lore_transport::quic::client::CongestionAlgorithm;
use lore_transport::quic::client::DEFAULT_EXPECTED_RTT_MS;
use lore_transport::quic::client::STREAM_COUNT;
use lore_transport::quic::client::TransportConfig;
use lore_transport::quic::client::insecure_client_auth;
use lore_transport::quic::command_header::CommandHeader;
use lore_transport::quic::storage_service::Command;
use lore_transport::test_util::holding_socket::HoldingSocket;
use lore_transport::test_util::marked_messages::write_marked_messages;
use quinn::ClientConfig;
use quinn::ConnectionError;
use quinn::Endpoint;
use quinn::EndpointConfig;
use quinn::ReadError;
use quinn::ReadExactError;
use quinn::RecvStream;
use quinn::SendStream;
use quinn::TokioRuntime;
use quinn::VarInt;
use quinn::crypto::rustls::QuicClientConfig;
use quinn_proto::ConnectionIdGenerator;
use quinn_proto::HashedConnectionIdGenerator;
use rand::random;
use tokio::io::AsyncWriteExt;
use zerocopy::IntoBytes;

use crate::quic::config_on_loopback_socket;
use crate::store::test_support::test_store_create;

fn untrusted_client_cert_paths() -> anyhow::Result<(PathBuf, PathBuf)> {
    let path = test_data_path();
    let cert = path.join("untrusted_cert.pem");
    let key = path.join("untrusted_key.pem");
    Ok((cert, key))
}

fn trusted_client_cert_paths() -> anyhow::Result<(PathBuf, PathBuf)> {
    let path = test_data_path();
    let cert = path.join("test_client_cert.pem");
    let key = path.join("test_client_key.pem");
    Ok((cert, key))
}

/// A running server and an open client stream to it.
///
/// Quinn's send and receive streams cannot be mocked, so exercising the stream handler needs
/// a real server. The server, endpoint and connection are held because dropping any of them
/// closes the stream.
struct Harness {
    send: SendStream,
    recv: RecvStream,
    connection: quinn::Connection,
    _server: QuinnServer,
    _endpoint: Endpoint,
}

impl Harness {
    /// Open an additional stream on the same connection.
    async fn open_stream(&self) -> (SendStream, RecvStream) {
        self.connection
            .open_bi()
            .await
            .expect("Failed to open additional stream")
    }
}

/// Send a request asking the handler for `behaviour`.
async fn request(send: &mut SendStream, behaviour: MockBehaviour, command_id: u32) {
    send.write(&CommandHeader::new(behaviour.opcode(), command_id, 0).to_bytes())
        .await
        .expect("Failed to write header");
    send.flush().await.expect("Failed flush");
}

/// Read one response header.
async fn response(recv: &mut RecvStream) -> CommandHeader {
    let mut buffer = [0u8; 8];
    recv.read_exact(&mut buffer)
        .await
        .expect("Failed to read response");
    CommandHeader::from_bytes(&buffer)
}

/// Serve `factory` for `protocol` on a loopback endpoint and open a client stream to it.
///
/// The client skips certificate verification and presents none of its own; the mTLS tests
/// build their endpoints by hand because varying exactly that is what they test.
async fn serve_and_connect(
    factory: Box<dyn StreamHandlerFactory>,
    protocol: &'static str,
) -> Harness {
    serve_and_connect_with_window(factory, protocol, None, None).await
}

/// Serves and connects as the harness does, with the client granting each stream `stream_window`
/// bytes of credit when set, so that a response larger than it stalls the server's writer until
/// the client reads, and with the server verifying client certificates and the client presenting
/// `client_cert`, its certificate and key paths, when set.
async fn serve_and_connect_with_window(
    factory: Box<dyn StreamHandlerFactory>,
    protocol: &'static str,
    stream_window: Option<u32>,
    client_cert: Option<(PathBuf, PathBuf)>,
) -> Harness {
    let client_transport = stream_window.map(|window| {
        let mut transport = quinn::TransportConfig::default();
        transport.stream_receive_window(VarInt::from_u32(window));
        transport
    });
    serve_and_connect_with_transport(factory, protocol, client_transport, client_cert).await
}

/// Serves and connects as the harness does, with the client running `client_transport` when set,
/// and with the server verifying client certificates and the client presenting `client_cert`, its
/// certificate and key paths, when set.
async fn serve_and_connect_with_transport(
    factory: Box<dyn StreamHandlerFactory>,
    protocol: &'static str,
    client_transport: Option<quinn::TransportConfig>,
    client_cert: Option<(PathBuf, PathBuf)>,
) -> Harness {
    let client_addr: SocketAddr = "0.0.0.0:0".parse().unwrap();
    let endpoint = Endpoint::client(client_addr).expect("Failed to create client endpoint");
    serve_and_connect_from(factory, protocol, client_transport, client_cert, endpoint).await
}

/// As [`serve_and_connect_with_transport`], connecting from `endpoint`.
async fn serve_and_connect_from(
    factory: Box<dyn StreamHandlerFactory>,
    protocol: &'static str,
    client_transport: Option<quinn::TransportConfig>,
    client_cert: Option<(PathBuf, PathBuf)>,
    mut endpoint: Endpoint,
) -> Harness {
    let (builder, server_addr) = config_on_loopback_socket();

    let (cert_path, key_path, ca_cert) = server_certs().expect("Bad cert paths");
    let builder = if client_cert.is_some() {
        builder
            .cert_chain(Some(ca_cert.clone()))
            .client_cert_verifier(
                build_cert_verifier(ca_cert).expect("Failed client cert verifier"),
            )
    } else {
        builder
    };
    let server = QuinnServer::start(
        builder
            .cert_file(cert_path)
            .pkey_file(key_path)
            .stream_handler_factory(factory)
            .build()
            .unwrap(),
    )
    .expect("Failed Quinn server start");

    let crypto_builder = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(insecure_client_auth::SkipServerVerification::new());
    let mut crypto_config = if let Some((cert, key)) = client_cert {
        crypto_builder
            .with_client_auth_cert(
                lore_transport::tls::load_certs(cert).expect("Bad client cert"),
                lore_transport::tls::load_private_key(key).expect("Bad client key"),
            )
            .expect("Failed client auth config")
    } else {
        crypto_builder.with_no_client_auth()
    };
    crypto_config.alpn_protocols = vec![protocol.as_bytes().into()];

    let mut client_config = ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(crypto_config).expect("Failed client config"),
    ));
    if let Some(transport) = client_transport {
        client_config.transport_config(Arc::new(transport));
    }

    endpoint.set_default_client_config(client_config);

    let connection = endpoint
        .connect(server_addr, "localhost")
        .unwrap()
        .await
        .unwrap();
    let (send, recv) = connection
        .open_bi()
        .await
        .expect("Failed to setup bidirectional channel");

    Harness {
        send,
        recv,
        connection,
        _server: server,
        _endpoint: endpoint,
    }
}

const MOCK_PROTOCOL: &str = "mock-test/0.1";
const MOCK_MAX_CHUNK: usize = 4096;

/// How long [`MockBehaviour::Block`] holds a permit: longer than any test runs, and unrelated
/// to the timeouts under test so changing one does not move the other.
const BLOCKING_HANDLER_SLEEP: Duration = Duration::from_secs(3600);

/// Time a refusal that involves no waiting is allowed to take, with room for a loaded host.
const SHED_BUDGET: Duration = Duration::from_secs(1);

/// The byte a [`MockBehaviour::Large`] response repeats.
const LARGE_BYTE: u8 = 0xCD;

/// How long [`MockBehaviour::Delay`] takes to answer.
const DELAYED_HANDLER_SLEEP: Duration = Duration::from_millis(100);

/// The command IDs of the [`MockBehaviour::Mark`] requests handled, across every test. Each test
/// marks random IDs, so tests running at once do not see each other's.
static HANDLED_MARKS: std::sync::Mutex<std::collections::BTreeSet<u32>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Whether the [`MockBehaviour::Mark`] request `command_id` is handled within `within`.
async fn marked_within(command_id: u32, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if HANDLED_MARKS
            .lock()
            .expect("the marks are not poisoned")
            .contains(&command_id)
        {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    false
}

#[derive(Debug, thiserror::Error)]
#[error("mock error")]
struct MockError;

/// What a request asks the handler to do, carried by the command opcode so that one service
/// instance can behave differently on different streams of a connection.
#[derive(Copy, Clone, Debug)]
enum MockBehaviour {
    /// Hold the permit for [`BLOCKING_HANDLER_SLEEP`].
    Block,
    /// Answer immediately.
    Echo,
    /// Answer with more bytes than [`MOCK_MAX_CHUNK`] allows.
    Oversized,
    /// Answer with [`MOCK_MAX_CHUNK`] bytes of [`LARGE_BYTE`].
    Large,
    /// Answer after [`DELAYED_HANDLER_SLEEP`].
    Delay,
    /// Record the request's command ID in [`HANDLED_MARKS`], then answer.
    Mark(u32),
    /// Authorize the connection, then answer.
    Authorize,
    /// Hold the permit until [`RELEASE_HOLD`] is notified, then answer.
    Hold,
}

/// Releases the [`MockBehaviour::Hold`] request a test sent. One test sends such a request.
static RELEASE_HOLD: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Marks a connection a [`MockBehaviour::Authorize`] request authorized.
struct MockAuthorized;

impl MockBehaviour {
    fn opcode(self) -> QuicOpCode {
        match self {
            MockBehaviour::Block => 1,
            MockBehaviour::Echo => 2,
            MockBehaviour::Oversized => 3,
            MockBehaviour::Large => 4,
            MockBehaviour::Delay => 5,
            MockBehaviour::Mark(_) => 6,
            MockBehaviour::Authorize => 7,
            MockBehaviour::Hold => 8,
        }
    }

    fn from_opcode(opcode: QuicOpCode) -> Option<Self> {
        [
            MockBehaviour::Block,
            MockBehaviour::Echo,
            MockBehaviour::Oversized,
            MockBehaviour::Large,
            MockBehaviour::Delay,
            MockBehaviour::Mark(0),
            MockBehaviour::Authorize,
            MockBehaviour::Hold,
        ]
        .into_iter()
        .find(|behaviour| behaviour.opcode() == opcode)
    }
}

struct MockService;

/// The `command_id` fields of the [`MockService`] request spans that have closed, across every
/// test running at once. A test reading it uses a random command ID, so the fixed IDs other tests
/// use do not collide with it.
static CLOSED_REQUEST_SPANS: std::sync::Mutex<std::collections::BTreeSet<u32>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// The subscriber [`MockService`] creates its request spans in, whichever thread builds them.
static REQUEST_SPANS: std::sync::LazyLock<tracing::Dispatch> = std::sync::LazyLock::new(|| {
    use tracing_subscriber::layer::SubscriberExt;
    tracing::Dispatch::new(tracing_subscriber::registry().with(SpanCloseRecorder))
});

/// Adds a span's command ID to [`CLOSED_REQUEST_SPANS`] when it closes.
struct SpanCloseRecorder;

/// A request span's `command_id` field.
struct CommandId(u32);

impl tracing::field::Visit for CommandId {
    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        if field.name() == "command_id" {
            self.0 = value as u32;
        }
    }

    fn record_debug(&mut self, _field: &tracing::field::Field, _value: &dyn std::fmt::Debug) {}
}

impl<S> tracing_subscriber::Layer<S> for SpanCloseRecorder
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        id: &tracing::span::Id,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut command_id = CommandId(0);
        attrs.record(&mut command_id);
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(command_id);
        }
    }

    fn on_close(&self, id: tracing::span::Id, ctx: tracing_subscriber::layer::Context<'_, S>) {
        let Some(span) = ctx.span(&id) else {
            return;
        };
        if let Some(CommandId(command_id)) = span.extensions().get::<CommandId>() {
            CLOSED_REQUEST_SPANS
                .lock()
                .expect("the closed spans are not poisoned")
                .insert(*command_id);
        }
    }
}

#[async_trait]
impl QuicService for MockService {
    type ParsedRequestType = MockBehaviour;
    type RequestParseErrorType = MockError;
    type RequestHandlerError = MockError;

    fn get_service_name_label(&self) -> &'static str {
        "mock_test"
    }

    fn parse_request_bytes(
        &self,
        header: &CommandHeader,
        _bytes: Bytes,
    ) -> Result<MockBehaviour, MockError> {
        match MockBehaviour::from_opcode(header.cmd).ok_or(MockError)? {
            MockBehaviour::Mark(_) => Ok(MockBehaviour::Mark(header.command_id)),
            behaviour => Ok(behaviour),
        }
    }

    async fn run_request_handler(
        &self,
        context: Arc<AttributeMap>,
        request: MockBehaviour,
    ) -> Result<Vec<Bytes>, MockError> {
        match request {
            MockBehaviour::Authorize => {
                context.insert(MockAuthorized);
                Ok(vec![Bytes::new()])
            }
            MockBehaviour::Block => {
                tokio::time::sleep(BLOCKING_HANDLER_SLEEP).await;
                Ok(vec![Bytes::new()])
            }
            MockBehaviour::Hold => {
                RELEASE_HOLD.notified().await;
                Ok(vec![Bytes::new()])
            }
            MockBehaviour::Echo => Ok(vec![Bytes::new()]),
            MockBehaviour::Oversized => Ok(vec![Bytes::from(vec![0xAB; MOCK_MAX_CHUNK + 1])]),
            MockBehaviour::Large => Ok(vec![Bytes::from(vec![LARGE_BYTE; MOCK_MAX_CHUNK])]),
            MockBehaviour::Delay => {
                tokio::time::sleep(DELAYED_HANDLER_SLEEP).await;
                Ok(vec![Bytes::new()])
            }
            MockBehaviour::Mark(command_id) => {
                HANDLED_MARKS
                    .lock()
                    .expect("the marks are not poisoned")
                    .insert(command_id);
                Ok(vec![Bytes::new()])
            }
        }
    }

    fn command_to_metrics_label(&self, _opcode: QuicOpCode) -> &'static str {
        "test_cmd"
    }

    fn transform_protocol_error(&self, _error: &MockError) -> ProtocolErrorInfo {
        ProtocolErrorInfo {
            response_error_code: QuicServiceError::Failed as QuicErrorStatus,
            message_handle_label: "mock_error",
            is_internal_error: true,
            is_appropriate_for_logging: true,
        }
    }

    fn max_chunk_size(&self) -> usize {
        MOCK_MAX_CHUNK
    }

    fn connection_authorized(&self, context: &AttributeMap) -> bool {
        context.get::<MockAuthorized>().is_some()
    }

    fn build_request_span(
        &self,
        header: &CommandHeader,
        _message: &MockBehaviour,
        _context: &Arc<AttributeMap>,
    ) -> tracing::Span {
        tracing::dispatcher::with_default(&REQUEST_SPANS, || {
            tracing::info_span!(
                parent: None,
                "MockRequest",
                command_id = header.command_id
            )
        })
    }
}

/// Limits generous enough not to interfere, with the ceiling derived as the server does.
fn test_limits() -> AdmissionLimits {
    let process_limit = 100;
    AdmissionLimits {
        process_limit,
        inflight_limit: process_limit * STREAM_COUNT as usize,
        handler_timeout: None,
        permit_timeout: None,
        slow_send_threshold: None,
    }
}

/// Factory serving one service under one protocol with explicit limits.
struct SingleServiceFactory {
    service_store: ServiceStore,
}

impl SingleServiceFactory {
    fn new<ServiceType: QuicService + 'static>(
        protocol: &'static str,
        make_service: fn() -> ServiceType,
        limits: AdmissionLimits,
    ) -> Self {
        Self::serving(protocol, make_service, limits, None)
    }

    /// As [`Self::new`], with each stream's held bytes and chunks capped at `held_limits` when set.
    fn serving<ServiceType: QuicService + 'static>(
        protocol: &'static str,
        make_service: fn() -> ServiceType,
        limits: AdmissionLimits,
        held_limits: Option<HeldLimits>,
    ) -> Self {
        let mut service_store = ServiceStore::default();
        service_store.add_service(
            protocol,
            Box::new(move |context: Arc<AttributeMap>| {
                let handler = StreamHandler::new(Arc::new(make_service()), context, limits);
                Box::new(match held_limits {
                    Some(held_limits) => handler.with_held_limits(held_limits),
                    None => handler,
                }) as Box<dyn StreamDataHandler>
            }) as StreamDataHandlerBuilder,
        );
        Self { service_store }
    }
}

impl StreamHandlerFactory for SingleServiceFactory {
    fn supported_protocols(&self) -> Vec<String> {
        self.service_store.get_supported_services()
    }

    fn get_stream_handler_builder(
        &self,
        protocol: &str,
    ) -> Option<(&&'static str, &StreamDataHandlerBuilder)> {
        self.service_store.get_stream_builder(protocol)
    }
}

#[tokio::test]
async fn test_command() {
    let repository = random::<Context>();

    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        let mut harness = serve_and_connect(
            Box::new(TestHandlerFactory::new(
                immutable_store,
                mutable_store.clone(),
            )),
            TEST_PROTOCOL,
        )
        .await;

        let token = "some-token";
        let token_bytes = token.as_bytes();

        let header = CommandHeader::new(
            Command::Authorize as QuicOpCode,
            random::<u32>(),
            size_of::<Context>() + token_bytes.len(),
        );
        let header_bytes = header.to_bytes();

        // Split across two writes, so the server has to buffer a partial header.
        harness
            .send
            .write(&header_bytes[..4])
            .await
            .expect("Failed to write header");
        harness.send.flush().await.expect("Failed flush");
        tokio::time::sleep(Duration::from_millis(1)).await;

        let mut data = bytes::BytesMut::new();
        data.extend_from_slice(&header_bytes[4..]);
        data.extend_from_slice(repository.as_bytes());
        data.extend_from_slice(token_bytes);

        harness
            .send
            .write(data.to_vec().as_slice())
            .await
            .expect("Failed to write data");
        harness.send.flush().await.expect("Failed flush");

        assert_eq!(
            header.response_success(0),
            response(&mut harness.recv).await
        );

        harness.send.finish().expect("Failed to finish stream");
    }))
    .await
    .expect("Test task failed");
}

#[tokio::test]
async fn server_with_mtls_rejects_clients_without_certs() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        // Unfortunately, there's no way to mock or otherwise fake Quinn Send/Recv streams, so in
        // order to test the stream handler we need to spin up an actual server instance.

        let (builder, server_addr) = config_on_loopback_socket();

        let client_addr: SocketAddr = "0.0.0.0:0".parse().unwrap();

        let (cert_path, key_path, ca_cert) = server_certs().expect("Bad cert paths");

        let _server = QuinnServer::start(
            builder
                .cert_file(cert_path)
                .pkey_file(key_path)
                .cert_chain(Some(ca_cert.clone()))
                .client_cert_verifier(
                    build_cert_verifier(ca_cert).expect("Failed client cert verifier"),
                )
                .stream_handler_factory(Box::new(TestHandlerFactory::new(
                    immutable_store,
                    mutable_store.clone(),
                )))
                .build()
                .unwrap(),
        )
        .expect("Failed Quinn server start");

        let mut crypto_config = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(insecure_client_auth::SkipServerVerification::new())
            // no certs provided - we should be rejected
            .with_no_client_auth();

        crypto_config.alpn_protocols = [TEST_PROTOCOL]
            .iter()
            .map(|alpn| alpn.as_bytes().into())
            .collect();

        let client_config = ClientConfig::new(Arc::new(
            QuicClientConfig::try_from(crypto_config).expect("Failed client config"),
        ));

        let mut endpoint = Endpoint::client(client_addr).expect("Failed to create client endpoint");
        endpoint.set_default_client_config(client_config);

        // it is expected the client can 'connect', as under the hood
        // the server client TLS handshake is still occurring
        let connection = endpoint
            .connect(server_addr, "localhost")
            .unwrap()
            .await
            .unwrap();
        let (mut send, mut recv) = connection
            .open_bi()
            .await
            .expect("Failed to setup bidirectional channel");

        // but when we try to do something with the connection (like receive data)
        // eventually the TLS handshake will have finished and reject our connection
        let mut response_buffer = [0u8; 8];
        let error = recv
            .read_exact(&mut response_buffer)
            .await
            .expect_err("receive should have failed");
        let ReadExactError::ReadError(read_error) = error else {
            panic!("Unexpected error type {error:?}");
        };
        let ReadError::ConnectionLost(connection_lost) = read_error else {
            panic!("Unexpected read error {read_error:?}");
        };
        let ConnectionError::ConnectionClosed(closed_error) = connection_lost else {
            panic!("Unexpected connection lost error {connection_lost:?}");
        };
        assert_eq!(closed_error.reason, "peer sent no certificates");

        // Close the client side of the stream.
        send.finish().expect("Failed to finish stream");
    }))
    .await
    .expect("Test task failed");
}

#[tokio::test]
async fn server_with_mtls_accepts_clients_with_certs() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        // Unfortunately, there's no way to mock or otherwise fake Quinn Send/Recv streams, so in
        // order to test the stream handler we need to spin up an actual server instance.

        let (builder, server_addr) = config_on_loopback_socket();

        let (cert_path, key_path, ca_cert) = server_certs().expect("Bad cert paths");
        let (client_cert, client_key) = trusted_client_cert_paths().expect("Bad client cert paths");

        let _server = QuinnServer::start(
            builder
                .cert_file(cert_path)
                .pkey_file(key_path)
                .cert_chain(Some(ca_cert.clone()))
                .client_cert_verifier(
                    build_cert_verifier(ca_cert.clone()).expect("Failed client cert verifier"),
                )
                .stream_handler_factory(Box::new(TestHandlerFactory::new(
                    immutable_store,
                    mutable_store.clone(),
                )))
                .build()
                .unwrap(),
        )
        .expect("Failed Quinn server start");

        // `s` suffix so the server's certificate is validated
        let remote_url = format!("quics://{server_addr}");
        let client = ReplicationStoreClient::connect(
            &remote_url,
            CertificateSettings {
                custom_ca: Some(ca_cert),
                client: Some(ClientCerts {
                    cert_file: client_cert,
                    pkey_file: client_key,
                }),
            },
            None,
            TransportConfig {
                max_bytes_bandwidth_per_second: 1_000_000,
                expected_rtt_ms: DEFAULT_EXPECTED_RTT_MS,
                congestion_algorithm: CongestionAlgorithm::Bbr,
                initial_cwnd: None,
            },
            CommandBehavior {
                message_limit: 10,
                permit_wait: CommandPermitWait::Refuse,
            },
            None,
            None,
        )
        .await
        .expect("Failed to establish client connection");

        // requests should be handled gracefully
        let (_, address, _) = generate_random();
        let client_error = client
            .get(Get {
                header: ReplicationHeader {
                    correlation_id: Default::default(),
                    repository: random(),
                },
                address,
            })
            .await
            .expect_err("Failed to get request");
        assert!(matches!(
            client_error,
            ReplicationStoreClientError::ServiceError(ReplicationServiceErrorCode::AddressNotFound)
        ));
    }))
    .await
    .expect("Test task failed");
}

#[tokio::test]
async fn server_with_mtls_rejects_clients_with_invalid_certs() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        // Unfortunately, there's no way to mock or otherwise fake Quinn Send/Recv streams, so in
        // order to test the stream handler we need to spin up an actual server instance.

        let (builder, server_addr) = config_on_loopback_socket();

        let (cert_path, key_path, ca_cert) = server_certs().expect("Bad cert paths");
        let (untrusted_cert, untrusted_key) =
            untrusted_client_cert_paths().expect("Bad untrusted cert paths");

        let _server = QuinnServer::start(
            builder
                .cert_file(cert_path.clone())
                .pkey_file(key_path.clone())
                .cert_chain(Some(ca_cert.clone()))
                .client_cert_verifier(
                    build_cert_verifier(ca_cert.clone()).expect("Failed client cert verifier"),
                )
                .stream_handler_factory(Box::new(TestHandlerFactory::new(
                    immutable_store,
                    mutable_store.clone(),
                )))
                .build()
                .unwrap(),
        )
        .expect("Failed Quinn server start");

        let remote_url = format!("quic://{server_addr}");
        let client = ReplicationStoreClient::connect(
            &remote_url,
            CertificateSettings {
                custom_ca: None,
                client: Some(ClientCerts {
                    cert_file: untrusted_cert,
                    pkey_file: untrusted_key,
                }),
            },
            None,
            TransportConfig {
                max_bytes_bandwidth_per_second: 1_000_000,
                expected_rtt_ms: DEFAULT_EXPECTED_RTT_MS,
                congestion_algorithm: CongestionAlgorithm::Bbr,
                initial_cwnd: None,
            },
            CommandBehavior {
                message_limit: 10,
                permit_wait: CommandPermitWait::Refuse,
            },
            None,
            None,
        )
        .await;

        // The client finishes its side of the handshake once it has validated the
        // server; the server's refusal of our untrusted certificate arrives after
        // that as a connection close. Whether that close lands before `connect`
        // returns is a race, so accept a refusal at either point — both show the
        // certificate was rejected.
        let Ok(client) = client else {
            return;
        };

        let (_, address, _) = generate_random();
        let client_error = client
            .get(Get {
                header: ReplicationHeader {
                    correlation_id: Default::default(),
                    repository: random(),
                },
                address,
            })
            .await
            .expect_err("request over a rejected connection must fail");
        assert!(matches!(
            client_error,
            ReplicationStoreClientError::ConnectionFailed
        ));
    }))
    .await
    .expect("Test task failed");
}

#[tokio::test]
async fn server_without_mtls_accepts_clients_without_certs() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        // Unfortunately, there's no way to mock or otherwise fake Quinn Send/Recv streams, so in
        // order to test the stream handler we need to spin up an actual server instance.

        let (builder, server_addr) = config_on_loopback_socket();

        let (cert_path, key_path, _) = server_certs().expect("Bad cert paths");

        let _server = QuinnServer::start(
            // no client_cert_verifier which defaults to NoClientAuth verifier
            builder
                .cert_file(cert_path.clone())
                .pkey_file(key_path.clone())
                .stream_handler_factory(Box::new(TestHandlerFactory::new(
                    immutable_store,
                    mutable_store.clone(),
                )))
                .build()
                .unwrap(),
        )
        .expect("Failed Quinn server start");

        let remote_url = format!("quic://{server_addr}");
        let client = ReplicationStoreClient::connect(
            &remote_url,
            CertificateSettings {
                custom_ca: None,
                client: None,
            },
            None,
            TransportConfig {
                max_bytes_bandwidth_per_second: 1_000_000,
                expected_rtt_ms: DEFAULT_EXPECTED_RTT_MS,
                congestion_algorithm: CongestionAlgorithm::Bbr,
                initial_cwnd: None,
            },
            CommandBehavior {
                message_limit: 10,
                permit_wait: CommandPermitWait::Refuse,
            },
            None,
            None,
        )
        .await
        .expect("Failed to establish client connection");

        // requests should be handled gracefully
        let (_, address, _) = generate_random();
        let client_error = client
            .get(Get {
                header: ReplicationHeader {
                    correlation_id: Default::default(),
                    repository: random(),
                },
                address,
            })
            .await
            .expect_err("Failed to get request");
        assert!(matches!(
            client_error,
            ReplicationStoreClientError::ServiceError(ReplicationServiceErrorCode::AddressNotFound)
        ));
    }))
    .await
    .expect("Test task failed");
}

#[tokio::test]
async fn unsupported_protocol_rejects_client() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        // Unfortunately, there's no way to mock or otherwise fake Quinn Send/Recv streams, so in
        // order to test the stream handler we need to spin up an actual server instance.

        let (builder, server_addr) = config_on_loopback_socket();

        let client_addr: SocketAddr = "0.0.0.0:0".parse().unwrap();

        let (cert_path, key_path, _) = server_certs().expect("Bad cert paths");

        let _server = QuinnServer::start(
            builder
                .cert_file(cert_path)
                .pkey_file(key_path)
                .stream_handler_factory(Box::new(TestHandlerFactory::new(
                    immutable_store,
                    mutable_store.clone(),
                )))
                .build()
                .unwrap(),
        )
        .expect("Failed Quinn server start");

        let mut crypto_config = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(insecure_client_auth::SkipServerVerification::new())
            .with_no_client_auth();

        crypto_config.alpn_protocols = ["no-test/0.2"]
            .iter()
            .map(|alpn| alpn.as_bytes().into())
            .collect();

        let client_config = ClientConfig::new(Arc::new(
            QuicClientConfig::try_from(crypto_config).expect("Failed client config"),
        ));

        let mut endpoint = Endpoint::client(client_addr).expect("Failed to create client endpoint");
        endpoint.set_default_client_config(client_config);

        let connection_error = endpoint
            .connect(server_addr, "localhost")
            .unwrap()
            .await
            .unwrap_err();
        let ConnectionError::ConnectionClosed(frame) = connection_error else {
            panic!("Unexpected error type {connection_error:?}");
        };
        assert_eq!(frame.reason, "peer doesn't support any known protocol");
    }))
    .await
    .expect("Test task failed");
}

#[tokio::test]
async fn handler_returns_error_when_response_exceeds_max_chunk_size() {
    let (_immutable_store, _mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        let mut harness = serve_and_connect(
            Box::new(SingleServiceFactory::new(
                MOCK_PROTOCOL,
                || MockService,
                test_limits(),
            )),
            MOCK_PROTOCOL,
        )
        .await;

        request(&mut harness.send, MockBehaviour::Oversized, random::<u32>()).await;

        let response = response(&mut harness.recv).await;
        assert!(
            response.error,
            "Expected error response for oversized message, got: {response:?}"
        );
        assert_eq!(
            response.size_or_status,
            QuicServiceError::Failed as u32,
            "Expected Failed error status for oversized response"
        );

        harness.send.finish().expect("Failed to finish stream");
    }))
    .await
    .expect("Test task failed");
}

/// Permit exhaustion is answered on the permit timeout rather than the handler timeout.
#[tokio::test]
async fn permit_exhaustion_is_answered_before_the_handler_timeout() {
    const HANDLER_TIMEOUT: Duration = Duration::from_secs(30);
    const PERMIT_TIMEOUT: Duration = Duration::from_millis(200);

    let (_immutable_store, _mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        let mut harness = serve_and_connect(
            Box::new(SingleServiceFactory::new(
                MOCK_PROTOCOL,
                || MockService,
                AdmissionLimits {
                    process_limit: 1,
                    handler_timeout: Some(HANDLER_TIMEOUT),
                    permit_timeout: Some(PERMIT_TIMEOUT),
                    ..test_limits()
                },
            )),
            MOCK_PROTOCOL,
        )
        .await;

        for command_id in [1, 2] {
            request(&mut harness.send, MockBehaviour::Block, command_id).await;
        }

        let started = Instant::now();
        let response = response(&mut harness.recv).await;
        let elapsed = started.elapsed();
        assert_eq!(
            response.command_id, 2,
            "expected the queued request to be answered first, got: {response:?}"
        );
        assert!(
            response.error,
            "expected an error response, got: {response:?}"
        );
        assert_eq!(
            response.size_or_status,
            QuicServiceError::SlowDown as u32,
            "expected SlowDown when no permit is available"
        );
        assert!(
            (PERMIT_TIMEOUT..PERMIT_TIMEOUT * 5).contains(&elapsed),
            "expected a wait of about {PERMIT_TIMEOUT:?}, took {elapsed:?}"
        );

        harness.send.finish().expect("Failed to finish stream");
    }))
    .await
    .expect("Test task failed");
}

/// The connection ceiling refuses outright, capping how many requests can be parked holding
/// a parsed payload -- which the per-stream permit wait alone does not.
#[tokio::test]
async fn connection_inflight_ceiling_sheds_without_waiting() {
    const HANDLER_TIMEOUT: Duration = Duration::from_secs(30);
    const PERMIT_TIMEOUT: Duration = Duration::from_secs(10);

    let (_immutable_store, _mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        let mut harness = serve_and_connect(
            Box::new(SingleServiceFactory::new(
                MOCK_PROTOCOL,
                || MockService,
                AdmissionLimits {
                    process_limit: 64,
                    inflight_limit: 1,
                    handler_timeout: Some(HANDLER_TIMEOUT),
                    permit_timeout: Some(PERMIT_TIMEOUT),
                    slow_send_threshold: None,
                },
            )),
            MOCK_PROTOCOL,
        )
        .await;

        for command_id in [1, 2] {
            request(&mut harness.send, MockBehaviour::Block, command_id).await;
        }

        let started = Instant::now();
        let response = response(&mut harness.recv).await;
        let elapsed = started.elapsed();
        assert_eq!(response.command_id, 2, "got: {response:?}");
        assert!(
            response.error,
            "expected an error response, got: {response:?}"
        );
        assert_eq!(
            response.size_or_status,
            QuicServiceError::SlowDown as u32,
            "expected SlowDown at the connection ceiling"
        );
        assert!(
            elapsed < SHED_BUDGET,
            "the ceiling must refuse outright, took {elapsed:?}"
        );

        harness.send.finish().expect("Failed to finish stream");
    }))
    .await
    .expect("Test task failed");
}

/// A request cannot report an error, so a header carrying the error bit tears the stream down
/// rather than being served.
#[tokio::test]
async fn a_request_header_carrying_the_error_bit_closes_the_stream() {
    let (_immutable_store, _mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        let mut harness = serve_and_connect(
            Box::new(SingleServiceFactory::new(
                MOCK_PROTOCOL,
                || MockService,
                test_limits(),
            )),
            MOCK_PROTOCOL,
        )
        .await;

        let header = CommandHeader::new(MockBehaviour::Echo.opcode(), 1, 0)
            .response_error(QuicServiceError::Failed as u32);
        harness
            .send
            .write(&header.to_bytes())
            .await
            .expect("Failed to write header");
        harness.send.flush().await.expect("Failed flush");

        let outcome = harness.recv.read_chunk(usize::MAX, false).await;
        assert!(
            outcome.is_err() || matches!(outcome, Ok(None)),
            "expected the stream to be closed, got: {outcome:?}"
        );
    }))
    .await
    .expect("Test task failed");
}

/// A request the service cannot parse is answered `InvalidCommand` and recorded, rather than
/// answered without reaching the operation latency metric at all.
#[tokio::test]
async fn unparseable_request_is_rejected() {
    const UNKNOWN_OPCODE: QuicOpCode = 99;

    let (_immutable_store, _mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        let mut harness = serve_and_connect(
            Box::new(SingleServiceFactory::new(
                MOCK_PROTOCOL,
                || MockService,
                test_limits(),
            )),
            MOCK_PROTOCOL,
        )
        .await;

        harness
            .send
            .write(&CommandHeader::new(UNKNOWN_OPCODE, 1, 0).to_bytes())
            .await
            .expect("Failed to write header");
        harness.send.flush().await.expect("Failed flush");

        let response = response(&mut harness.recv).await;
        assert_eq!(response.command_id, 1, "got: {response:?}");
        assert!(
            response.error,
            "expected an error response, got: {response:?}"
        );
        assert_eq!(
            response.size_or_status,
            QuicServiceError::InvalidCommand as u32,
            "expected InvalidCommand for a request the service cannot parse"
        );

        harness.send.finish().expect("Failed to finish stream");
    }))
    .await
    .expect("Test task failed");
}

/// Both the stream permit and the connection admission count come back down when a request
/// completes, so capacity does not degrade as requests are served.
///
/// The limits leave slack of one because the spawned task answers before releasing, so a
/// client can see its response a moment ahead of the release.
#[tokio::test]
async fn permits_are_released_when_a_request_completes() {
    const REQUESTS: u32 = 20;

    let (_immutable_store, _mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        let mut harness = serve_and_connect(
            Box::new(SingleServiceFactory::new(
                MOCK_PROTOCOL,
                || MockService,
                AdmissionLimits {
                    process_limit: 2,
                    inflight_limit: 2,
                    ..test_limits()
                },
            )),
            MOCK_PROTOCOL,
        )
        .await;

        for command_id in 1..=REQUESTS {
            request(&mut harness.send, MockBehaviour::Echo, command_id).await;
            let served = response(&mut harness.recv).await;
            assert_eq!(served.command_id, command_id, "got: {served:?}");
            assert!(
                !served.error,
                "request {command_id} was refused, so a permit from an earlier request was \
                     never released: {served:?}"
            );
        }

        harness.send.finish().expect("Failed to finish stream");
    }))
    .await
    .expect("Test task failed");
}

/// Each stream has its own permit pool, so saturating one does not refuse work on another
/// stream of the same connection.
#[tokio::test]
async fn stream_permit_pools_are_independent() {
    const PERMIT_TIMEOUT: Duration = Duration::from_millis(200);

    let (_immutable_store, _mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        let mut harness = serve_and_connect(
            Box::new(SingleServiceFactory::new(
                MOCK_PROTOCOL,
                || MockService,
                AdmissionLimits {
                    process_limit: 1,
                    inflight_limit: 8,
                    handler_timeout: Some(Duration::from_secs(30)),
                    permit_timeout: Some(PERMIT_TIMEOUT),
                    slow_send_threshold: None,
                },
            )),
            MOCK_PROTOCOL,
        )
        .await;
        let (mut send_b, mut recv_b) = harness.open_stream().await;

        // Occupy the first stream's only permit, then have it refuse a second request.
        for command_id in [1, 2] {
            request(&mut harness.send, MockBehaviour::Block, command_id).await;
        }
        let refused = response(&mut harness.recv).await;
        assert_eq!(refused.command_id, 2, "got: {refused:?}");
        assert_eq!(
            refused.size_or_status,
            QuicServiceError::SlowDown as u32,
            "the saturated stream should refuse its second request"
        );

        request(&mut send_b, MockBehaviour::Echo, 3).await;
        let served = response(&mut recv_b).await;
        assert_eq!(served.command_id, 3, "got: {served:?}");
        assert!(
            !served.error,
            "a second stream was refused while the first was saturated, so the permit pool \
                 is shared across the connection rather than per stream: {served:?}"
        );

        harness.send.finish().expect("Failed to finish stream");
        send_b.finish().expect("Failed to finish stream");
    }))
    .await
    .expect("Test task failed");
}

#[tokio::test]
async fn test_v4_authorize_put_get_query_stop() {
    use lore_base::types::Fragment;
    use lore_transport::quic::command_header::COMMAND_HEADER_SIZE_V4;

    let repository = random::<Context>();

    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");

    let (fragment, address, payload) = generate_random();
    let (_, other_address, _) = generate_random();

    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        let (builder, server_addr) = config_on_loopback_socket();

        let client_addr: SocketAddr = "0.0.0.0:0".parse().unwrap();
        let (cert_path, key_path, _) = server_certs().expect("Bad cert paths");

        let _server = QuinnServer::start(
            builder
                .cert_file(cert_path)
                .pkey_file(key_path)
                .stream_handler_factory(Box::new(TestHandlerFactory::new(
                    immutable_store,
                    mutable_store,
                )))
                .build()
                .unwrap(),
        )
        .expect("Failed Quinn server start");

        let mut crypto_config = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(insecure_client_auth::SkipServerVerification::new())
            .with_no_client_auth();

        crypto_config.alpn_protocols = [TEST_PROTOCOL_V4]
            .iter()
            .map(|alpn| alpn.as_bytes().into())
            .collect();

        let client_config = ClientConfig::new(Arc::new(
            QuicClientConfig::try_from(crypto_config).expect("Failed client config"),
        ));

        let mut endpoint = Endpoint::client(client_addr).expect("Failed to create client endpoint");
        endpoint.set_default_client_config(client_config);

        let connection = endpoint
            .connect(server_addr, "localhost")
            .unwrap()
            .await
            .unwrap();

        let (mut send, mut recv) = connection
            .open_bi()
            .await
            .expect("Failed to setup bidirectional channel");

        let mut cmd_id: u32 = 0;
        let mut next_cmd_id = || {
            cmd_id += 1;
            cmd_id
        };

        // Helper: send a v4 command and read the response header
        async fn send_v4_cmd(
            send: &mut quinn::SendStream,
            recv: &mut quinn::RecvStream,
            header: CommandHeader,
            payload: &[u8],
        ) -> CommandHeader {
            send.write(&header.to_bytes_v4())
                .await
                .expect("write header");
            send.write(payload).await.expect("write payload");
            send.flush().await.expect("flush");

            let mut buf = [0u8; COMMAND_HEADER_SIZE_V4];
            recv.read_exact(&mut buf).await.expect("read response");
            CommandHeader::from_bytes_v4(&buf)
        }

        // Helper: read response payload
        async fn read_payload(recv: &mut quinn::RecvStream, len: usize) -> Vec<u8> {
            let mut buf = vec![0u8; len];
            recv.read_exact(&mut buf).await.expect("read payload");
            buf
        }

        // === Authorize Start ===
        let corr_id = b"test-corr-id";
        let mut auth_payload = Vec::new();
        auth_payload.push(0u8); // action = start
        auth_payload.extend_from_slice(repository.as_bytes());
        auth_payload.push(corr_id.len() as u8);
        auth_payload.extend_from_slice(corr_id);
        auth_payload.extend_from_slice(&0u16.to_le_bytes()); // no token

        let id = next_cmd_id();
        let resp = send_v4_cmd(
            &mut send,
            &mut recv,
            CommandHeader::new_with_session(
                Command::Authorize as QuicOpCode,
                id,
                auth_payload.len(),
                0,
            ),
            &auth_payload,
        )
        .await;

        assert!(!resp.error, "Authorize start failed: {resp:?}");
        assert_eq!(resp.size_or_status, 4);
        let session_id_bytes = read_payload(&mut recv, 4).await;
        let session_id = u32::from_le_bytes(session_id_bytes.try_into().unwrap());
        assert!(session_id >= 1);

        // === Put a fragment via the protocol ===
        let mut put_payload = Vec::new();
        put_payload.extend_from_slice(address.as_bytes());
        put_payload.extend_from_slice(fragment.as_bytes());
        put_payload.extend_from_slice(&payload);

        let id = next_cmd_id();
        let resp = send_v4_cmd(
            &mut send,
            &mut recv,
            CommandHeader::new_with_session(
                Command::Put as QuicOpCode,
                id,
                put_payload.len(),
                session_id,
            ),
            &put_payload,
        )
        .await;

        assert!(!resp.error, "Put failed: {resp:?}");
        assert_eq!(resp.command_id, id);
        assert_eq!(resp.session_id, session_id);
        assert_eq!(resp.size_or_status, 0); // empty response

        // === Get the fragment we just put ===
        let get_payload = address.as_bytes().to_vec();
        let id = next_cmd_id();
        let resp = send_v4_cmd(
            &mut send,
            &mut recv,
            CommandHeader::new_with_session(
                Command::Get as QuicOpCode,
                id,
                get_payload.len(),
                session_id,
            ),
            &get_payload,
        )
        .await;

        assert!(!resp.error, "Get failed: {resp:?}");
        assert_eq!(resp.command_id, id);
        assert_eq!(resp.session_id, session_id);
        assert!(resp.size_or_status > 0);

        let get_data = read_payload(&mut recv, resp.size_or_status as usize).await;
        // Response is Fragment + payload bytes
        assert!(get_data.len() >= size_of::<Fragment>());
        let returned_payload = &get_data[size_of::<Fragment>()..];
        assert_eq!(returned_payload, payload.as_ref());

        // === Get a non-existent address should fail ===
        let other_get_payload = other_address.as_bytes().to_vec();
        let id = next_cmd_id();
        let resp = send_v4_cmd(
            &mut send,
            &mut recv,
            CommandHeader::new_with_session(
                Command::Get as QuicOpCode,
                id,
                other_get_payload.len(),
                session_id,
            ),
            &other_get_payload,
        )
        .await;

        assert!(resp.error, "Get non-existent should fail");
        assert_eq!(resp.command_id, id);
        // NotFound = 4
        assert_eq!(resp.size_or_status, 4);

        // === Query: one existing, one non-existent ===
        let mut query_payload = Vec::new();
        query_payload.extend_from_slice(address.as_bytes());
        query_payload.extend_from_slice(other_address.as_bytes());

        let id = next_cmd_id();
        let resp = send_v4_cmd(
            &mut send,
            &mut recv,
            CommandHeader::new_with_session(
                Command::Query as QuicOpCode,
                id,
                query_payload.len(),
                session_id,
            ),
            &query_payload,
        )
        .await;

        assert!(!resp.error, "Query failed: {resp:?}");
        assert_eq!(resp.command_id, id);
        assert_eq!(resp.size_or_status, 2); // 2 results, one byte each

        let query_results = read_payload(&mut recv, 2).await;
        assert_eq!(query_results[0], 0); // ExistFullMatch for the put address
        assert_eq!(query_results[1], 3); // NotFound for other address

        // === Second session with different correlation ID ===
        let corr_id_2 = b"test-corr-id-2";
        let mut auth_payload_2 = Vec::new();
        auth_payload_2.push(0u8); // action = start
        auth_payload_2.extend_from_slice(repository.as_bytes());
        auth_payload_2.push(corr_id_2.len() as u8);
        auth_payload_2.extend_from_slice(corr_id_2);
        auth_payload_2.extend_from_slice(&0u16.to_le_bytes()); // no token

        let id = next_cmd_id();
        let resp = send_v4_cmd(
            &mut send,
            &mut recv,
            CommandHeader::new_with_session(
                Command::Authorize as QuicOpCode,
                id,
                auth_payload_2.len(),
                0,
            ),
            &auth_payload_2,
        )
        .await;

        assert!(!resp.error, "Authorize start session 2 failed: {resp:?}");
        assert_eq!(resp.size_or_status, 4);
        let session_id_2_bytes = read_payload(&mut recv, 4).await;
        let session_id_2 = u32::from_le_bytes(session_id_2_bytes.try_into().unwrap());
        assert!(session_id_2 >= 1);
        assert_ne!(session_id_2, session_id, "Sessions must have different IDs");

        // === Put a second fragment via session 2 ===
        let (fragment2, address2, payload2) = generate_random();
        let mut put_payload_2 = Vec::new();
        put_payload_2.extend_from_slice(address2.as_bytes());
        put_payload_2.extend_from_slice(fragment2.as_bytes());
        put_payload_2.extend_from_slice(&payload2);

        let id = next_cmd_id();
        let resp = send_v4_cmd(
            &mut send,
            &mut recv,
            CommandHeader::new_with_session(
                Command::Put as QuicOpCode,
                id,
                put_payload_2.len(),
                session_id_2,
            ),
            &put_payload_2,
        )
        .await;

        assert!(!resp.error, "Put via session 2 failed: {resp:?}");
        assert_eq!(resp.session_id, session_id_2);

        // === Get fragment via session 2 ===
        let get_payload_2 = address2.as_bytes().to_vec();
        let id = next_cmd_id();
        let resp = send_v4_cmd(
            &mut send,
            &mut recv,
            CommandHeader::new_with_session(
                Command::Get as QuicOpCode,
                id,
                get_payload_2.len(),
                session_id_2,
            ),
            &get_payload_2,
        )
        .await;

        assert!(!resp.error, "Get via session 2 failed: {resp:?}");
        assert_eq!(resp.session_id, session_id_2);
        assert!(resp.size_or_status > 0);

        let get_data_2 = read_payload(&mut recv, resp.size_or_status as usize).await;
        let returned_payload_2 = &get_data_2[size_of::<Fragment>()..];
        assert_eq!(returned_payload_2, payload2.as_ref());

        // === Copy via session 1: copy fragment2 within same repo ===
        let mut copy_payload = Vec::new();
        copy_payload.extend_from_slice(repository.as_bytes()); // source_repo (16 bytes)
        copy_payload.extend_from_slice(address2.hash.as_bytes()); // source hash (32 bytes)
        copy_payload.extend_from_slice(address2.context.as_bytes()); // source context (16 bytes)
        // v4 wire bumped Copy to 80 bytes — append target_context. This test preserves
        // the source's context so the destination tuple is the same as the source's
        // (cross-partition copy) — matching the legacy semantics.
        copy_payload.extend_from_slice(address2.context.as_bytes()); // target context (16 bytes)

        let id = next_cmd_id();
        let resp = send_v4_cmd(
            &mut send,
            &mut recv,
            CommandHeader::new_with_session(
                Command::Copy as QuicOpCode,
                id,
                copy_payload.len(),
                session_id,
            ),
            &copy_payload,
        )
        .await;

        assert!(!resp.error, "Copy via session 1 failed: {resp:?}");
        assert_eq!(resp.session_id, session_id);

        // === GetMetadata via session 2: both addresses should exist ===
        let mut query_payload_2 = Vec::new();
        query_payload_2.extend_from_slice(address.as_bytes());
        query_payload_2.extend_from_slice(address2.as_bytes());

        let id = next_cmd_id();
        let resp = send_v4_cmd(
            &mut send,
            &mut recv,
            CommandHeader::new_with_session(
                Command::Query as QuicOpCode,
                id,
                query_payload_2.len(),
                session_id_2,
            ),
            &query_payload_2,
        )
        .await;

        assert!(!resp.error, "GetMetadata via session 2 failed: {resp:?}");
        assert_eq!(resp.size_or_status, 2);
        let query_results_2 = read_payload(&mut recv, 2).await;
        assert_eq!(query_results_2[0], 0, "address from session 1 should exist");
        assert_eq!(query_results_2[1], 0, "address from session 2 should exist");

        // === Authorize Stop session 1 ===
        let id = next_cmd_id();
        let resp = send_v4_cmd(
            &mut send,
            &mut recv,
            CommandHeader::new_with_session(Command::Authorize as QuicOpCode, id, 1, session_id),
            &[1u8], // action = stop
        )
        .await;

        assert!(!resp.error, "Authorize stop session 1 failed: {resp:?}");
        assert_eq!(resp.size_or_status, 0);

        // === Session 2 should still work after session 1 stopped ===
        let id = next_cmd_id();
        let resp = send_v4_cmd(
            &mut send,
            &mut recv,
            CommandHeader::new_with_session(
                Command::Get as QuicOpCode,
                id,
                get_payload_2.len(),
                session_id_2,
            ),
            &get_payload_2,
        )
        .await;

        assert!(
            !resp.error,
            "Get via session 2 after session 1 stopped should work"
        );
        let _ = read_payload(&mut recv, resp.size_or_status as usize).await;

        // === Get with stopped session 1 should fail ===
        let id = next_cmd_id();
        let resp = send_v4_cmd(
            &mut send,
            &mut recv,
            CommandHeader::new_with_session(
                Command::Get as QuicOpCode,
                id,
                get_payload.len(),
                session_id,
            ),
            &get_payload,
        )
        .await;

        assert!(resp.error, "Get on stopped session 1 should fail");

        // === Authorize Stop session 2 ===
        let id = next_cmd_id();
        let resp = send_v4_cmd(
            &mut send,
            &mut recv,
            CommandHeader::new_with_session(Command::Authorize as QuicOpCode, id, 1, session_id_2),
            &[1u8], // action = stop
        )
        .await;

        assert!(!resp.error, "Authorize stop session 2 failed: {resp:?}");

        send.finish().expect("Failed to finish stream");
    }))
    .await
    .expect("Test task failed");
}

/// Whether this platform spreads the datagrams arriving at one port across sockets bound to it.
const SPREADS_ACROSS_SOCKETS: bool = cfg!(any(target_os = "linux", target_os = "android"));

/// Sockets the multi-socket server binds.
const SOCKETS: NonZeroUsize = NonZeroUsize::new(4).unwrap();

/// Clients, or rebinds of one client, a test tries for the hash to reach every socket, or another
/// one: enough that it fails to by chance one time in ten million.
const MAX_ATTEMPTS: u32 = 64;

/// Time a loopback exchange is allowed to take, with room for a loaded host.
const LOOPBACK_BUDGET: Duration = Duration::from_secs(5);

/// Serve [`MockService`] as `builder` configures, with the test certificate.
fn serve_mock(builder: QuinnConfigBuilder) -> QuinnServer {
    let (cert_path, key_path, _) = server_certs().expect("Bad cert paths");
    QuinnServer::start(
        builder
            .cert_file(cert_path)
            .pkey_file(key_path)
            .stream_handler_factory(Box::new(SingleServiceFactory::new(
                MOCK_PROTOCOL,
                || MockService,
                test_limits(),
            )))
            .build()
            .unwrap(),
    )
    .expect("Failed Quinn server start")
}

/// Serve [`MockService`] on [`SOCKETS`] sockets sharing one free loopback port.
fn serve_on_sockets() -> QuinnServer {
    serve_mock(
        QuinnConfigBuilder::new()
            .address("127.0.0.1:0".parse().unwrap())
            .num_sockets(SOCKETS),
    )
}

/// Connect to `server_addr` from a client endpoint of its own, so from a source port of its own.
async fn connect_new_client(server_addr: SocketAddr) -> (Endpoint, quinn::Connection) {
    let mut crypto_config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(insecure_client_auth::SkipServerVerification::new())
        .with_no_client_auth();
    crypto_config.alpn_protocols = vec![MOCK_PROTOCOL.as_bytes().into()];
    let client_config = ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(crypto_config).expect("Failed client config"),
    ));

    let mut endpoint =
        Endpoint::client("127.0.0.1:0".parse().unwrap()).expect("Failed to create client endpoint");
    endpoint.set_default_client_config(client_config);
    let connection = endpoint
        .connect(server_addr, "localhost")
        .unwrap()
        .await
        .expect("Failed to connect");
    (endpoint, connection)
}

/// Ask `connection` for an echo of `command_id` and wait for it.
async fn echo(connection: &quinn::Connection, command_id: u32) -> anyhow::Result<()> {
    let (mut send, mut recv) = connection.open_bi().await?;
    send.write_all(&CommandHeader::new(MockBehaviour::Echo.opcode(), command_id, 0).to_bytes())
        .await?;
    let mut buffer = [0u8; 8];
    recv.read_exact(&mut buffer).await?;
    let served = CommandHeader::from_bytes(&buffer);
    anyhow::ensure!(
        served.command_id == command_id && !served.error,
        "got: {served:?}"
    );
    Ok(())
}

/// Connect clients, each from a source port of its own and each served an echo, until every
/// socket of `server` has accepted one or [`MAX_ATTEMPTS`] have connected.
async fn connect_to_every_socket(server: &QuinnServer) -> Vec<(Endpoint, quinn::Connection)> {
    let server_addr = server
        .socket_addrs()
        .expect("Failed to read the socket addresses")[0];
    let mut clients = Vec::new();
    for command_id in 0..MAX_ATTEMPTS {
        let (endpoint, connection) = connect_new_client(server_addr).await;
        echo(&connection, command_id)
            .await
            .expect("Client was not served");
        clients.push((endpoint, connection));
        if server.socket_handshakes().iter().all(|count| *count > 0) {
            break;
        }
    }
    clients
}

/// Clients the kernel spreads across the sockets are each served, whichever socket's endpoint
/// their datagrams reach.
#[tokio::test]
async fn clients_spread_across_the_sockets_are_all_served() {
    let (_immutable_store, _mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        let server = serve_on_sockets();
        let clients = connect_to_every_socket(&server).await;

        let handshakes = server.socket_handshakes();
        let expected = if SPREADS_ACROSS_SOCKETS {
            SOCKETS.get()
        } else {
            1
        };
        assert_eq!(handshakes.len(), expected, "got: {handshakes:?}");
        assert_eq!(
            handshakes.iter().sum::<u64>(),
            clients.len() as u64,
            "got: {handshakes:?}"
        );
        assert!(
            handshakes.iter().all(|count| *count > 0),
            "a socket served no client, so the kernel did not spread them: {handshakes:?}"
        );
    }))
    .await
    .expect("Test task failed");
}

#[tokio::test]
async fn closing_the_server_closes_the_connections_on_every_socket() {
    let (_immutable_store, _mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        let server = serve_on_sockets();
        let clients = connect_to_every_socket(&server).await;

        tokio::time::timeout(LOOPBACK_BUDGET, server.close())
            .await
            .expect("The server did not close in time");
        for (_, connection) in &clients {
            let closed = tokio::time::timeout(LOOPBACK_BUDGET, connection.closed())
                .await
                .expect("A connection was not closed in time");
            assert!(
                matches!(closed, ConnectionError::ApplicationClosed(_)),
                "got: {closed:?}"
            );
        }
    }))
    .await
    .expect("Test task failed");
}

/// A client whose address changes reaches another socket's endpoint, which resets the connection
/// rather than leaving it to time out.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[tokio::test]
async fn a_client_reaching_another_socket_is_reset() {
    let (_immutable_store, _mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        let server = serve_on_sockets();
        let server_addr = server
            .socket_addrs()
            .expect("Failed to read the socket addresses")[0];
        let (endpoint, connection) = connect_new_client(server_addr).await;

        for command_id in 0..MAX_ATTEMPTS {
            endpoint
                .rebind(UdpSocket::bind("127.0.0.1:0").unwrap())
                .expect("Failed to rebind");
            let served = tokio::time::timeout(LOOPBACK_BUDGET, echo(&connection, command_id))
                .await
                .expect("The connection was neither served nor reset in time");
            if served.is_err() {
                let reason = connection.close_reason();
                assert!(
                    matches!(reason, Some(ConnectionError::Reset)),
                    "got: {reason:?}"
                );
                return;
            }
        }
        panic!("No rebind reached another socket");
    }))
    .await
    .expect("Test task failed");
}

#[test]
fn a_socket_recognises_the_connection_ids_of_its_siblings_and_no_others() {
    const IDS: u32 = 1000;

    let keys: Arc<[u64]> = Arc::new([random(), random()]);
    let own = SocketConnectionIdGenerator::new(keys[0], keys.clone());
    let mut sibling = SocketConnectionIdGenerator::new(keys[1], keys.clone());
    let mut stranger = HashedConnectionIdGenerator::from_key(random());
    for _ in 0..IDS {
        let issued = sibling.generate_cid();
        assert!(own.validate(&issued).is_ok(), "rejected {issued:?}");
        let foreign = stranger.generate_cid();
        assert!(own.validate(&foreign).is_err(), "accepted {foreign:?}");
    }
}

#[tokio::test]
async fn a_socket_the_caller_bound_is_served_alone() {
    let (_immutable_store, _mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        let (builder, addr) = config_on_loopback_socket();

        let server = serve_mock(builder.num_sockets(SOCKETS));

        let addrs = server
            .socket_addrs()
            .expect("Failed to read the socket addresses");
        assert_eq!(addrs, vec![addr]);
    }))
    .await
    .expect("Test task failed");
}

#[cfg(any(target_os = "linux", target_os = "android"))]
#[tokio::test]
async fn the_default_is_16_sockets_or_one_per_processor_if_fewer() {
    let (_immutable_store, _mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        let server = serve_mock(QuinnConfigBuilder::new().address("127.0.0.1:0".parse().unwrap()));

        let addrs = server
            .socket_addrs()
            .expect("Failed to read the socket addresses");
        assert_eq!(
            addrs.len(),
            lore_base::runtime::processor_count().min(16),
            "got: {addrs:?}"
        );
    }))
    .await
    .expect("Test task failed");
}

mod write_responses {
    use super::*;

    /// Below a [`MockBehaviour::Large`] response, so that one stalls the server's writer until the
    /// client reads.
    const STALLING_WINDOW: u32 = 1024;

    /// Reads one response, header and payload.
    async fn full_response(recv: &mut RecvStream) -> (CommandHeader, Vec<u8>) {
        let header = response(recv).await;
        let mut payload = vec![
            0;
            if header.error {
                0
            } else {
                header.size_or_status as usize
            }
        ];
        recv.read_exact(&mut payload)
            .await
            .expect("Failed to read response payload");
        (header, payload)
    }

    /// Sends an unparsable request.
    async fn unparseable_request(send: &mut SendStream, command_id: u32) {
        send.write(&CommandHeader::new(0xEE, command_id, 0).to_bytes())
            .await
            .expect("Failed to write header");
    }

    /// Serves [`MockService`] with `limits` to a client that grants each stream only
    /// [`STALLING_WINDOW`] bytes, and stalls the server's writer on the client's stream with a
    /// [`MockBehaviour::Large`] response, `stall_id`, that the client does not read. Returns once
    /// the server has said the stream is blocked on the client's credit.
    async fn stall_the_writer(limits: AdmissionLimits, stall_id: u32) -> Harness {
        let mut harness = serve_and_connect_with_window(
            Box::new(SingleServiceFactory::new(
                MOCK_PROTOCOL,
                || MockService,
                limits,
            )),
            MOCK_PROTOCOL,
            Some(STALLING_WINDOW),
            None,
        )
        .await;
        request(&mut harness.send, MockBehaviour::Large, stall_id).await;
        let deadline = Instant::now() + Duration::from_secs(5);
        while harness.connection.stats().frame_rx.stream_data_blocked == 0 {
            assert!(
                Instant::now() < deadline,
                "the server's writer never blocked on the client's credit"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        harness
    }

    /// Whether the [`MockService`] request span of `command_id` closes within `within`.
    async fn span_closed_within(command_id: u32, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if CLOSED_REQUEST_SPANS
                .lock()
                .expect("the closed spans are not poisoned")
                .contains(&command_id)
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        false
    }

    /// A request's span stays open until its response is written, so the response is reported
    /// in it.
    #[tokio::test]
    async fn a_request_span_stays_open_until_its_response_is_written() {
        let (_immutable_store, _mutable_store, execution) =
            test_store_create().await.expect("Failed to create store");
        lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
            let stalled = random::<u32>();
            let mut harness = stall_the_writer(test_limits(), stalled).await;

            assert!(
                !span_closed_within(stalled, Duration::from_millis(300)).await,
                "the span closed before its response was written"
            );

            full_response(&mut harness.recv).await;
            assert!(
                span_closed_within(stalled, Duration::from_secs(5)).await,
                "the span stayed open after its response was written"
            );
        }))
        .await
        .expect("Test task failed");
    }

    /// Responses to many requests on one stream, some larger than the client's credit, each
    /// arrive whole, every one of them.
    #[tokio::test]
    async fn responses_to_many_requests_on_a_stream_each_arrive_whole() {
        let (_immutable_store, _mutable_store, execution) =
            test_store_create().await.expect("Failed to create store");
        lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
            let mut harness = serve_and_connect_with_window(
                Box::new(SingleServiceFactory::new(
                    MOCK_PROTOCOL,
                    || MockService,
                    test_limits(),
                )),
                MOCK_PROTOCOL,
                Some(STALLING_WINDOW),
                None,
            )
            .await;

            let requests = 1..=20;
            for command_id in requests.clone() {
                let behaviour = if command_id % 2 == 0 {
                    MockBehaviour::Large
                } else {
                    MockBehaviour::Echo
                };
                request(&mut harness.send, behaviour, command_id).await;
            }

            let mut answered = std::collections::BTreeSet::new();
            for _ in requests.clone() {
                let (header, payload) = full_response(&mut harness.recv).await;
                assert!(!header.error, "got: {header:?}");
                let expected = if header.command_id % 2 == 0 {
                    vec![LARGE_BYTE; MOCK_MAX_CHUNK]
                } else {
                    vec![]
                };
                assert_eq!(payload, expected, "response {}", header.command_id);
                answered.insert(header.command_id);
            }
            assert_eq!(answered, requests.collect());

            harness.send.finish().expect("Failed to finish stream");
        }))
        .await
        .expect("Test task failed");
    }

    /// A request still being handled when the client finishes its side of the stream has its
    /// response written before the server finishes the stream.
    #[tokio::test]
    async fn a_request_handled_after_the_client_finishes_is_answered_before_the_stream_ends() {
        let (_immutable_store, _mutable_store, execution) =
            test_store_create().await.expect("Failed to create store");
        lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
            let mut harness = serve_and_connect(
                Box::new(SingleServiceFactory::new(
                    MOCK_PROTOCOL,
                    || MockService,
                    test_limits(),
                )),
                MOCK_PROTOCOL,
            )
            .await;

            request(&mut harness.send, MockBehaviour::Delay, 7).await;
            harness.send.finish().expect("Failed to finish stream");

            let (header, _) = full_response(&mut harness.recv).await;
            assert!(!header.error, "got: {header:?}");
            assert_eq!(header.command_id, 7);
            let rest = harness
                .recv
                .read_to_end(64)
                .await
                .expect("the stream ends after the response");
            assert!(rest.is_empty(), "got {} more bytes", rest.len());
        }))
        .await
        .expect("Test task failed");
    }

    /// A rejection while the stream's writer waits for the client's credit does not stop the
    /// server reading the client's next request.
    #[tokio::test]
    async fn a_rejection_behind_a_stalled_write_does_not_stop_the_reading() {
        let (_immutable_store, _mutable_store, execution) =
            test_store_create().await.expect("Failed to create store");
        lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
            let mut harness = stall_the_writer(test_limits(), 1).await;

            unparseable_request(&mut harness.send, 2).await;
            let after = random::<u32>();
            request(&mut harness.send, MockBehaviour::Mark(0), after).await;

            assert!(
                marked_within(after, Duration::from_secs(5)).await,
                "the request after the rejection was never handled"
            );
        }))
        .await
        .expect("Test task failed");
    }

    /// Up to [`QUEUED_REJECTIONS_PER_STREAM`] rejections a stalled writer has not written, the
    /// server keeps reading the stream.
    #[tokio::test]
    async fn rejections_up_to_the_queued_limit_do_not_stop_the_reading() {
        let (_immutable_store, _mutable_store, execution) =
            test_store_create().await.expect("Failed to create store");
        lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
            let mut harness = stall_the_writer(test_limits(), 1).await;

            for command_id in 2..2 + QUEUED_REJECTIONS_PER_STREAM as u32 {
                unparseable_request(&mut harness.send, command_id).await;
            }
            let after = random::<u32>();
            request(&mut harness.send, MockBehaviour::Mark(0), after).await;

            assert!(
                marked_within(after, Duration::from_secs(5)).await,
                "the server stopped reading before the rejection limit"
            );
        }))
        .await
        .expect("Test task failed");
    }

    /// A response waiting for the client's credit holds its stream permit until it is written, so
    /// a request that needs the permit is handled only once the client reads.
    #[tokio::test]
    async fn a_response_waiting_for_credit_holds_its_stream_permit() {
        let (_immutable_store, _mutable_store, execution) =
            test_store_create().await.expect("Failed to create store");
        lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
            let limits = AdmissionLimits {
                process_limit: 1,
                // Longer than the test, so the waiting request is never refused.
                permit_timeout: Some(Duration::from_secs(3600)),
                ..test_limits()
            };
            let mut harness = stall_the_writer(limits, 1).await;

            let waiting = random::<u32>();
            request(&mut harness.send, MockBehaviour::Mark(0), waiting).await;
            assert!(
                !marked_within(waiting, Duration::from_millis(300)).await,
                "a request was handled while the stalled response held the stream's permit"
            );

            let (stalled, payload) = full_response(&mut harness.recv).await;
            assert_eq!(stalled.command_id, 1);
            assert_eq!(payload, vec![LARGE_BYTE; MOCK_MAX_CHUNK]);
            assert!(
                marked_within(waiting, Duration::from_secs(5)).await,
                "the request was not handled once the stalled response was written"
            );
            let answered = response(&mut harness.recv).await;
            assert_eq!(answered.command_id, waiting);
            assert!(!answered.error, "got: {answered:?}");
        }))
        .await
        .expect("Test task failed");
    }

    /// Past [`QUEUED_REJECTIONS_PER_STREAM`] rejections a stalled writer has not written, the
    /// server stops reading the stream until the client reads its responses.
    #[tokio::test]
    async fn rejections_past_the_queued_limit_wait_for_the_writer() {
        let (_immutable_store, _mutable_store, execution) =
            test_store_create().await.expect("Failed to create store");
        lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
            let mut harness = stall_the_writer(test_limits(), 1).await;

            let rejected = 2..2 + QUEUED_REJECTIONS_PER_STREAM as u32 + 1;
            for command_id in rejected.clone() {
                unparseable_request(&mut harness.send, command_id).await;
            }
            let after = random::<u32>();
            request(&mut harness.send, MockBehaviour::Mark(0), after).await;

            assert!(
                !marked_within(after, Duration::from_millis(300)).await,
                "the server read past the rejection limit"
            );

            // The large response, then the rejections.
            for _ in 0..1 + rejected.len() {
                full_response(&mut harness.recv).await;
            }
            assert!(
                marked_within(after, Duration::from_secs(5)).await,
                "the request after the rejections was never handled"
            );
        }))
        .await
        .expect("Test task failed");
    }

    /// A write that fails releases the connection admission of every response queued on the
    /// stream, so the connection serves other streams again.
    #[tokio::test]
    async fn a_failed_write_releases_the_admission_of_every_queued_response() {
        let (_immutable_store, _mutable_store, execution) =
            test_store_create().await.expect("Failed to create store");
        lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
            // The three stalled responses take the connection's three admissions.
            const STALLED: u32 = 3;
            let limits = AdmissionLimits {
                inflight_limit: STALLED as usize,
                ..test_limits()
            };
            let mut harness = stall_the_writer(limits, 1).await;
            // Each handled once it holds its admission, which it keeps while its response waits
            // behind the stalled one.
            for _ in 2..=STALLED {
                let queued = random::<u32>();
                request(&mut harness.send, MockBehaviour::Mark(0), queued).await;
                assert!(
                    marked_within(queued, Duration::from_secs(5)).await,
                    "a request behind the stalled response was never handled"
                );
            }

            let (mut send, mut recv) = harness.open_stream().await;
            let mut command_id = 100;
            request(&mut send, MockBehaviour::Echo, command_id).await;
            let refused = response(&mut recv).await;
            command_id += 1;
            assert!(
                refused.error,
                "a request was admitted past the stalled responses: {refused:?}"
            );
            assert_eq!(refused.size_or_status, QuicServiceError::SlowDown as u32);

            harness
                .recv
                .stop(VarInt::from_u32(0))
                .expect("the stream is open");

            // As many requests at once as there were stalled responses, each holding its
            // admission while it is handled, are all admitted only once every stalled response
            // has released its own.
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                for _ in 0..STALLED {
                    request(&mut send, MockBehaviour::Delay, command_id).await;
                    command_id += 1;
                }
                let mut refused = 0;
                for _ in 0..STALLED {
                    let answered = response(&mut recv).await;
                    if answered.error {
                        assert_eq!(answered.size_or_status, QuicServiceError::SlowDown as u32);
                        refused += 1;
                    }
                }
                if refused == 0 {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "the stopped stream's responses still hold {refused} admissions"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }))
        .await
        .expect("Test task failed");
    }
}

mod handle_stream {
    use std::future::Future;
    use std::task::Poll;

    use quinn::crypto::rustls::QuicServerConfig;
    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::PrivateKeyDer;
    use rustls::pki_types::pem::PemObject;

    use super::*;

    /// More requests than a task's budget allows it to take in one poll.
    const REQUESTS: u32 = 1000;

    /// A client connection and the server's side of it, accepted by a bare endpoint rather than
    /// a server, so that a test runs the stream handler itself. The endpoints keep the
    /// connection open.
    async fn bare_connection() -> (quinn::Connection, quinn::Connection, Endpoint, Endpoint) {
        let certificate = lore_transport::tls::generate_self_signed(vec!["127.0.0.1".to_string()])
            .expect("self-signed certificate");
        let chain = vec![
            CertificateDer::from_pem_slice(certificate.cert_pem.as_bytes()).expect("certificate"),
        ];
        let key = PrivateKeyDer::from_pem_slice(certificate.key_pem.as_bytes()).expect("key");
        let server_tls = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .expect("server certificate");
        let server_config = quinn::ServerConfig::with_crypto(Arc::new(
            QuicServerConfig::try_from(server_tls).expect("QUIC server crypto"),
        ));
        let loopback: SocketAddr = "127.0.0.1:0".parse().expect("loopback address");
        let server = Endpoint::server(server_config, loopback).expect("server endpoint");

        let client_tls = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(insecure_client_auth::SkipServerVerification::new())
            .with_no_client_auth();
        let mut client = Endpoint::client(loopback).expect("client endpoint");
        client.set_default_client_config(ClientConfig::new(Arc::new(
            QuicClientConfig::try_from(client_tls).expect("QUIC client crypto"),
        )));

        let connecting = client
            .connect(server.local_addr().expect("server address"), "localhost")
            .expect("connect");
        let incoming = server.accept().await.expect("incoming connection");
        let (client_side, server_side) =
            tokio::join!(async { connecting.await.expect("client side") }, async {
                incoming.await.expect("server side")
            });
        (client_side, server_side, client, server)
    }

    /// Polls `handling` once, in a poll of the test that starts with a full budget, and answers
    /// whether it gave way.
    async fn gives_way(mut handling: std::pin::Pin<&mut impl Future>) -> bool {
        tokio::task::yield_now().await;
        std::future::poll_fn(|cx| Poll::Ready(handling.as_mut().poll(cx).is_pending())).await
    }

    /// A stream's read loop whose stream already holds many requests, each taking a permit
    /// without waiting, gives way to other tasks before it has read them all, so it never holds
    /// its worker for as long as requests keep arriving.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_read_loop_gives_way_while_its_stream_holds_requests() {
        let (_immutable_store, _mutable_store, execution) =
            test_store_create().await.expect("Failed to create store");
        LORE_CONTEXT
            .scope(execution, async {
                let (client, server, _client_endpoint, _server_endpoint) = bare_connection().await;
                let (mut send, mut recv) = client.open_bi().await.expect("open a stream");
                request(&mut send, MockBehaviour::Echo, 1).await;
                let (answers, mut requests) = server.accept_bi().await.expect("accept the stream");
                let process_limit = 2 * REQUESTS as usize;
                let handler = StreamHandler::new(
                    Arc::new(MockService),
                    Arc::new(AttributeMap::default()),
                    AdmissionLimits {
                        process_limit,
                        inflight_limit: process_limit * STREAM_COUNT as usize,
                        ..test_limits()
                    },
                );
                let mut handling = std::pin::pin!(handler.handle_stream(&mut requests, answers));
                // The read loop's first read finds only the first request, so quinn has nothing
                // buffered to merge into fewer chunks when the rest arrive.
                assert!(gives_way(handling.as_mut()).await);

                let rest: Vec<u8> = (2..=REQUESTS)
                    .flat_map(|command_id| {
                        CommandHeader::new(MockBehaviour::Echo.opcode(), command_id, 0).to_bytes()
                    })
                    .collect();
                send.write_all(&rest).await.expect("write the requests");
                send.finish().expect("finish the requests");
                let stopped = send.stopped().await.expect("the requests acknowledged");
                assert_eq!(stopped, None);

                assert!(
                    gives_way(handling.as_mut()).await,
                    "the read loop read every request in one poll"
                );
                tokio::time::timeout(Duration::from_secs(10), handling)
                    .await
                    .expect("the read loop finished")
                    .expect("the requests were read");
                let mut answered = std::collections::BTreeSet::new();
                for _ in 1..=REQUESTS {
                    let header = response(&mut recv).await;
                    assert!(!header.error, "got: {header:?}");
                    answered.insert(header.command_id);
                }
                assert_eq!(answered, (1..=REQUESTS).collect());
            })
            .await;
    }
}

/// Byte caps below one [`MOCK_MAX_CHUNK`] message, so that a part of one passes them.
const TEST_HELD_BYTES_LIMITS: HeldLimits = HeldLimits {
    unauthorized: Held {
        bytes: 256,
        chunks: u64::MAX,
    },
    authorized: Held {
        bytes: 2048,
        chunks: u64::MAX,
    },
};

/// Chunk caps that a part of one [`MOCK_MAX_CHUNK`] message, sent one byte per chunk, passes.
const TEST_HELD_CHUNKS_LIMITS: HeldLimits = HeldLimits {
    unauthorized: Held {
        bytes: u64::MAX,
        chunks: 4,
    },
    authorized: Held {
        bytes: u64::MAX,
        chunks: 16,
    },
};

/// Serves [`MockService`] with `held_limits`, or without held caps when unset, and opens a client
/// stream to it, the client presenting `client_cert` when set as [`serve_and_connect_with_window`]
/// does.
async fn serve_with_held_limits(
    held_limits: Option<HeldLimits>,
    client_cert: Option<(PathBuf, PathBuf)>,
) -> Harness {
    serve_and_connect_with_window(
        Box::new(SingleServiceFactory::serving(
            MOCK_PROTOCOL,
            || MockService,
            test_limits(),
            held_limits,
        )),
        MOCK_PROTOCOL,
        None,
        client_cert,
    )
    .await
}

/// Writes `bytes` to `send` and flushes it.
async fn send_bytes(send: &mut SendStream, bytes: &[u8]) {
    send.write_all(bytes).await.expect("Failed to write");
    send.flush().await.expect("Failed flush");
}

/// Writes `bytes` to `send` and waits until the client has sent them, so that they travel in a
/// STREAM frame of their own and the server reads them as a chunk of their own.
async fn send_chunk(connection: &quinn::Connection, send: &mut SendStream, bytes: &[u8]) {
    let frames_sent = connection.stats().frame_tx.stream;
    send_bytes(send, bytes).await;
    tokio::time::timeout(LOOPBACK_BUDGET, async {
        while connection.stats().frame_tx.stream == frames_sent {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("The client did not send the chunk in time");
}

/// Writes the header of a request with a payload of `payload_size` bytes, which the request's
/// stream then holds as it arrives.
async fn send_request_header(send: &mut SendStream, payload_size: usize) {
    send_bytes(
        send,
        &CommandHeader::new(MockBehaviour::Echo.opcode(), 1, payload_size).to_bytes(),
    )
    .await;
}

/// Has the server answer a request on the stream, so that the server reads the stream unordered
/// before the chunks under test arrive. quinn merges the contiguous frames a stream holds when its
/// first unordered read starts.
async fn start_reading(send: &mut SendStream, recv: &mut RecvStream) {
    request(send, MockBehaviour::Echo, 1).await;
    assert!(!response(recv).await.error);
}

/// Writes the header of a request with a payload of [`MOCK_MAX_CHUNK`] bytes as [`send_chunk`]
/// writes a chunk, so that the payload bytes after it travel in frames of their own.
async fn send_request_header_chunk(connection: &quinn::Connection, send: &mut SendStream) {
    send_chunk(
        connection,
        send,
        &CommandHeader::new(MockBehaviour::Echo.opcode(), 1, MOCK_MAX_CHUNK).to_bytes(),
    )
    .await;
}

/// Asserts that the connection still answers a request, on a stream of its own.
async fn assert_connection_answers(harness: &Harness) {
    let (mut send, mut recv) = harness.open_stream().await;
    request(&mut send, MockBehaviour::Echo, 2).await;
    let header = tokio::time::timeout(LOOPBACK_BUDGET, response(&mut recv))
        .await
        .expect("The connection did not answer in time");
    assert!(!header.error, "got: {header:?}");
}

/// Asserts that the server closes the connection with [`HELD_OVER_CAP_CLOSE_CODE`].
async fn assert_closed_over_held_cap(connection: &quinn::Connection) {
    let closed = tokio::time::timeout(LOOPBACK_BUDGET, connection.closed())
        .await
        .expect("The connection was not closed in time");
    let ConnectionError::ApplicationClosed(close) = closed else {
        panic!("expected an application close, got: {closed:?}");
    };
    assert_eq!(close.error_code, VarInt::from_u32(HELD_OVER_CAP_CLOSE_CODE));
}

/// Authorizes the connection of `harness` through [`MockBehaviour::Authorize`].
async fn authorize(harness: &mut Harness) {
    request(&mut harness.send, MockBehaviour::Authorize, 1).await;
    assert!(!response(&mut harness.recv).await.error);
}

/// A burst of complete requests past the lower cap, read at once, is framed and answered, and its
/// connection stays open: framing them leaves nothing held, as when the stream was read a chunk
/// at a time.
#[tokio::test]
async fn a_burst_of_complete_requests_past_the_cap_is_framed_not_closed() {
    let (_immutable_store, _mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        let mut harness = serve_with_held_limits(Some(TEST_HELD_BYTES_LIMITS), None).await;
        let header_size = CommandHeader::default().to_bytes().len();
        let requests = TEST_HELD_BYTES_LIMITS.unauthorized.bytes as usize / header_size + 1;
        let bytes: Vec<u8> = (1..=requests as u32)
            .flat_map(|command_id| {
                CommandHeader::new(MockBehaviour::Echo.opcode(), command_id, 0).to_bytes()
            })
            .collect();

        send_bytes(&mut harness.send, &bytes).await;

        let mut answered = std::collections::BTreeSet::new();
        for _ in 0..requests {
            let header = tokio::time::timeout(LOOPBACK_BUDGET, response(&mut harness.recv))
                .await
                .expect("The burst was not answered in time");
            assert!(!header.error, "got: {header:?}");
            answered.insert(header.command_id);
        }
        assert_eq!(answered, (1..=requests as u32).collect());
        assert_connection_answers(&harness).await;
    }))
    .await
    .expect("Test task failed");
}

/// A batch is read with the room left under the cap of a connection authorized or not, in bytes
/// and in chunks, as its limits, with no more than [`READ_BATCH_CHUNKS`] chunks, and with no room
/// once the cap is reached.
#[test]
fn a_batch_is_read_with_the_room_left_under_the_cap() {
    let limits = HeldLimits {
        unauthorized: Held {
            bytes: 1000,
            chunks: 40,
        },
        authorized: Held {
            bytes: 5000,
            chunks: 400,
        },
    };
    let held = |bytes, chunks| Held { bytes, chunks };

    assert_eq!(limits.batch_room(false, held(300, 10)), (700, 30));
    assert_eq!(
        limits.batch_room(false, held(0, 0)),
        (1000, READ_BATCH_CHUNKS)
    );
    assert_eq!(
        limits.batch_room(true, held(300, 10)),
        (4700, READ_BATCH_CHUNKS)
    );
    assert_eq!(limits.batch_room(false, held(1000, 40)), (0, 0));
    assert_eq!(limits.batch_room(false, held(1200, 50)), (0, 0));
}

/// Requests each a little smaller than the lower cap, arriving in packets that together pass it,
/// are framed and answered, and the connection stays open: once each chunk is framed, the
/// assembler holds no more than the part of one request.
#[tokio::test]
async fn requests_held_across_packets_past_the_cap_are_framed_not_closed() {
    let (_immutable_store, _mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        let mut harness = serve_with_held_limits(Some(TEST_HELD_BYTES_LIMITS), None).await;
        start_reading(&mut harness.send, &mut harness.recv).await;
        let header_size = CommandHeader::default().to_bytes().len();
        let payload_size = TEST_HELD_BYTES_LIMITS.unauthorized.bytes as usize - header_size - 6;
        let requests = 12;
        let bytes: Vec<u8> = (2..requests + 2)
            .flat_map(|command_id| {
                let mut request =
                    CommandHeader::new(MockBehaviour::Echo.opcode(), command_id, payload_size)
                        .to_bytes()
                        .to_vec();
                request.resize(header_size + payload_size, 0x5a);
                request
            })
            .collect();

        send_bytes(&mut harness.send, &bytes).await;

        let mut answered = std::collections::BTreeSet::new();
        for _ in 0..requests {
            let header = tokio::time::timeout(LOOPBACK_BUDGET, response(&mut harness.recv))
                .await
                .expect("The requests were not answered in time");
            assert!(!header.error, "got: {header:?}");
            answered.insert(header.command_id);
        }
        assert_eq!(answered, (2..requests + 2).collect());
        assert_connection_answers(&harness).await;
    }))
    .await
    .expect("Test task failed");
}

/// Held chunks caps of two: the message tracked behind a gap once a mark past it opens another,
/// and a chunk of that other message.
const TEST_HELD_TWO_CHUNKS: HeldLimits = HeldLimits {
    unauthorized: Held {
        bytes: u64::MAX,
        chunks: 2,
    },
    authorized: Held {
        bytes: u64::MAX,
        chunks: 2,
    },
};

/// A request that starts behind a gap, in a batch whose next chunk completes it, is framed and
/// answered under a cap that framing its start takes the stream to, and the connection stays open:
/// the cap is checked against what the assembler holds once a chunk is framed, as a reader taking
/// a chunk at a time checks it.
///
/// The client sends three packets, a write of its own each, and holds them back: the first
/// request, whole, then the second request in two parts. The test sends the second and third. The
/// stream's reader waits for a permit that a held request keeps until a request on another stream,
/// sent after those packets, is answered, so that it reads them in one batch of two chunks: the
/// start of the second request, which moves the first, behind the gap, into the messages tracked
/// and holds a chunk of its own, two in all; and the rest of the second, which completes it. The
/// client declares no packet lost, so it sends no part again before the test sends it: parts
/// declared lost together go out again as one range, which a packet can cut, sending the rest in a
/// datagram short enough to pass. A probe the client sends meanwhile is short and carries no
/// stream data.
#[tokio::test]
async fn a_request_started_behind_a_gap_and_completed_later_in_its_batch_is_not_closed() {
    /// Longer than the test runs, so that the reader waits for the held request's permit.
    const PERMIT_TIMEOUT: Duration = Duration::from_secs(60);
    /// The payload bytes of each write: past the 600 bytes ([`holding_socket::DATA_PACKET`]) past
    /// which a [`HoldingSocket`] holds a datagram, and short of a 1200-byte packet, so that each
    /// write goes out whole in a packet of its own.
    ///
    /// [`holding_socket::DATA_PACKET`]: lore_transport::test_util::holding_socket::DATA_PACKET
    const PART: usize = 700;
    /// The client's time threshold for declaring a packet lost, as a factor of the round trip:
    /// far past the test's length, and finite, since quinn multiplies a duration by it.
    const NEVER_LOST: f32 = 1e6;

    /// Waits until `socket` has held `datagrams` datagrams, failing after [`LOOPBACK_BUDGET`].
    async fn held(socket: &HoldingSocket, datagrams: usize) {
        tokio::time::timeout(LOOPBACK_BUDGET, socket.until_held(datagrams))
            .await
            .expect("The client did not send the packet in time");
    }

    let (_immutable_store, _mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        let socket = HoldingSocket::bind_loopback().expect("Failed to bind the client socket");
        let endpoint = Endpoint::new_with_abstract_socket(
            EndpointConfig::default(),
            None,
            socket.clone(),
            Arc::new(TokioRuntime),
        )
        .expect("Failed to create client endpoint");
        let mut transport = quinn::TransportConfig::default();
        transport
            .accept_marked_stream_frames()
            .mtu_discovery_config(None)
            .packet_threshold(u32::MAX)
            .time_threshold(NEVER_LOST);
        let mut harness = serve_and_connect_from(
            Box::new(SingleServiceFactory::serving(
                MOCK_PROTOCOL,
                || MockService,
                AdmissionLimits {
                    process_limit: 1,
                    permit_timeout: Some(PERMIT_TIMEOUT),
                    ..test_limits()
                },
                Some(TEST_HELD_TWO_CHUNKS),
            )),
            MOCK_PROTOCOL,
            Some(transport),
            None,
            endpoint,
        )
        .await;
        start_reading(&mut harness.send, &mut harness.recv).await;

        // In one chunk: a mark handled once the reader frames the chunk, a request that keeps the
        // stream's one permit until released, and a request the reader then waits on.
        let mark = random();
        let stalling: Vec<u8> = [
            (MockBehaviour::Mark(0), mark),
            (MockBehaviour::Hold, 2),
            (MockBehaviour::Echo, 3),
        ]
        .into_iter()
        .flat_map(|(behaviour, command_id)| {
            CommandHeader::new(behaviour.opcode(), command_id, 0).to_bytes()
        })
        .collect();
        send_bytes(&mut harness.send, &stalling).await;
        assert!(
            marked_within(mark, LOOPBACK_BUDGET).await,
            "The reader did not frame the stalling requests in time"
        );

        socket.hold();
        write_marked_messages(
            &mut harness.send,
            MockBehaviour::Echo.opcode(),
            &[(4, PART)],
        )
        .await;
        held(&socket, 1).await;
        let second_header = Bytes::copy_from_slice(
            &CommandHeader::new(MockBehaviour::Echo.opcode(), 5, 2 * PART).to_bytes(),
        );
        let written = harness
            .send
            .write_message_chunks(
                &mut [second_header, Bytes::from(vec![5; PART])],
                std::iter::once(0),
            )
            .await
            .expect("Failed to write");
        assert_eq!(
            written.chunks, 2,
            "The second request's start was written in part"
        );
        held(&socket, 2).await;
        send_bytes(&mut harness.send, &[5; PART]).await;
        held(&socket, 3).await;
        socket
            .send(1..3)
            .expect("Failed to send the packets after the gap");
        assert_connection_answers(&harness).await;
        RELEASE_HOLD.notify_one();

        let mut answered = std::collections::BTreeSet::new();
        while !answered.contains(&5) {
            let header = tokio::time::timeout(LOOPBACK_BUDGET, response(&mut harness.recv))
                .await
                .expect("The second request was not answered in time");
            answered.insert(header.command_id);
        }
        assert_eq!(answered, [mark, 2, 3, 5].into());

        socket.release().expect("Failed to send the held packets");
        let header = tokio::time::timeout(LOOPBACK_BUDGET, response(&mut harness.recv))
            .await
            .expect("The first request was not answered in time");
        assert_eq!(header.command_id, 4);
        assert_connection_answers(&harness).await;
    }))
    .await
    .expect("Test task failed");
}

/// Each message a mark opens counts against the held chunks cap, so a peer marking one-byte
/// messages, each behind a gap, before its connection is authorized is refused once it passes the
/// default cap on chunks, which the server closes the connection for. Each message holds a single
/// byte, so the cap on bytes alone would let it open millions.
#[test]
fn one_byte_marks_before_authorization_are_refused_past_the_chunk_cap() {
    use lore_transport::quic::chunking::ChunkRefusal;
    use lore_transport::quic::chunking::ParallelChunking;

    let cap = DEFAULT_UNAUTHORIZED_STREAM_HELD;
    let mut assembler = ParallelChunking::new(
        CommandHeader::default().to_bytes().len(),
        MOCK_MAX_CHUNK,
        None,
    );
    let mut messages = Vec::new();
    let refused = (1..=cap.chunks + 1).find_map(|mark| {
        let chunk = quinn::Chunk {
            offset: mark * 16,
            bytes: Bytes::from_static(&[0]),
            marked: true,
        };
        assembler
            .resolve_capped_into(chunk, cap, &mut messages)
            .err()
            .map(|refusal| (mark, refusal))
    });

    assert!(messages.is_empty());
    assert!(
        matches!(
            refused,
            Some((mark, ChunkRefusal::HeldOverCap(held)))
                if mark == cap.chunks + 1 && held.chunks == cap.chunks + 1
        ),
        "got {refused:?}"
    );
}

#[tokio::test]
async fn a_stream_over_the_lower_cap_before_authorization_closes_the_connection() {
    let (_immutable_store, _mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        let mut harness = serve_with_held_limits(Some(TEST_HELD_BYTES_LIMITS), None).await;
        let header_size = CommandHeader::default().to_bytes().len();
        let over = TEST_HELD_BYTES_LIMITS.unauthorized.bytes as usize + 1 - header_size;

        send_request_header(&mut harness.send, MOCK_MAX_CHUNK).await;
        send_bytes(&mut harness.send, &vec![0x5a; over]).await;
        assert_closed_over_held_cap(&harness.connection).await;
    }))
    .await
    .expect("Test task failed");
}

#[tokio::test]
async fn a_stream_of_an_authorized_connection_closes_it_only_over_the_higher_cap() {
    let (_immutable_store, _mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        let mut harness = serve_with_held_limits(Some(TEST_HELD_BYTES_LIMITS), None).await;
        let header_size = CommandHeader::default().to_bytes().len();
        let within = TEST_HELD_BYTES_LIMITS.authorized.bytes as usize - header_size;

        authorize(&mut harness).await;

        let (mut send, _recv) = harness.open_stream().await;
        send_request_header(&mut send, MOCK_MAX_CHUNK).await;
        send_bytes(&mut send, &vec![0x5a; within]).await;
        assert_connection_answers(&harness).await;

        send_bytes(&mut send, &[0x5a]).await;
        assert_closed_over_held_cap(&harness.connection).await;
    }))
    .await
    .expect("Test task failed");
}

#[tokio::test]
async fn a_stream_of_a_connection_with_a_verified_client_certificate_takes_the_higher_cap() {
    let (_immutable_store, _mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        let client_cert = trusted_client_cert_paths().expect("Bad client cert paths");
        let mut harness =
            serve_with_held_limits(Some(TEST_HELD_BYTES_LIMITS), Some(client_cert)).await;
        let header_size = CommandHeader::default().to_bytes().len();
        let within = TEST_HELD_BYTES_LIMITS.authorized.bytes as usize - header_size;

        send_request_header(&mut harness.send, MOCK_MAX_CHUNK).await;
        send_bytes(&mut harness.send, &vec![0x5a; within]).await;
        assert_connection_answers(&harness).await;

        send_bytes(&mut harness.send, &[0x5a]).await;
        assert_closed_over_held_cap(&harness.connection).await;
    }))
    .await
    .expect("Test task failed");
}

#[tokio::test]
async fn a_stream_over_the_lower_chunk_cap_before_authorization_closes_the_connection() {
    let (_immutable_store, _mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        let mut harness = serve_with_held_limits(Some(TEST_HELD_CHUNKS_LIMITS), None).await;

        start_reading(&mut harness.send, &mut harness.recv).await;
        send_request_header_chunk(&harness.connection, &mut harness.send).await;
        for _ in 0..TEST_HELD_CHUNKS_LIMITS.unauthorized.chunks {
            send_chunk(&harness.connection, &mut harness.send, &[0x5a]).await;
        }
        assert_connection_answers(&harness).await;

        send_chunk(&harness.connection, &mut harness.send, &[0x5a]).await;
        assert_closed_over_held_cap(&harness.connection).await;
    }))
    .await
    .expect("Test task failed");
}

#[tokio::test]
async fn a_stream_of_an_authorized_connection_closes_it_only_over_the_higher_chunk_cap() {
    let (_immutable_store, _mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        let mut harness = serve_with_held_limits(Some(TEST_HELD_CHUNKS_LIMITS), None).await;

        authorize(&mut harness).await;

        let (mut send, mut recv) = harness.open_stream().await;
        start_reading(&mut send, &mut recv).await;
        send_request_header_chunk(&harness.connection, &mut send).await;
        for _ in 0..TEST_HELD_CHUNKS_LIMITS.authorized.chunks {
            send_chunk(&harness.connection, &mut send, &[0x5a]).await;
        }
        assert_connection_answers(&harness).await;

        send_chunk(&harness.connection, &mut send, &[0x5a]).await;
        assert_closed_over_held_cap(&harness.connection).await;
    }))
    .await
    .expect("Test task failed");
}

#[tokio::test]
async fn a_stream_handler_without_held_limits_holds_past_the_default_caps() {
    let (_immutable_store, _mutable_store, execution) =
        test_store_create().await.expect("Failed to create store");
    lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
        let mut harness = serve_with_held_limits(None, None).await;

        start_reading(&mut harness.send, &mut harness.recv).await;
        send_request_header_chunk(&harness.connection, &mut harness.send).await;
        for _ in 0..=DEFAULT_UNAUTHORIZED_STREAM_HELD.chunks {
            send_chunk(&harness.connection, &mut harness.send, &[0x5a]).await;
        }

        assert_connection_answers(&harness).await;
    }))
    .await
    .expect("Test task failed");
}

mod marked_frames {
    use lore_transport::quic::MARK_INSIDE_MESSAGE_CLOSE_CODE;

    use super::*;

    /// Caps no stream reaches, so that the held-cap path runs without refusing.
    const UNREACHED_HELD_LIMITS: HeldLimits = HeldLimits {
        unauthorized: Held {
            bytes: u64::MAX,
            chunks: u64::MAX,
        },
        authorized: Held {
            bytes: u64::MAX,
            chunks: u64::MAX,
        },
    };

    /// Serves [`MockService`] with `held_limits`, or without held caps when unset, and opens a
    /// client stream to it, the client accepting marked stream frames as Lore's client does where
    /// `client_accepts`.
    async fn serve_mock(client_accepts: bool, held_limits: Option<HeldLimits>) -> Harness {
        let client_transport = client_accepts.then(|| {
            let mut transport = quinn::TransportConfig::default();
            transport.accept_marked_stream_frames();
            transport
        });
        serve_and_connect_with_transport(
            Box::new(SingleServiceFactory::serving(
                MOCK_PROTOCOL,
                || MockService,
                test_limits(),
                held_limits,
            )),
            MOCK_PROTOCOL,
            client_transport,
            None,
        )
        .await
    }

    /// Asks for a [`MockBehaviour::Large`] answer, which spans packets, and reads it whole.
    async fn read_large_answer(harness: &mut Harness) {
        request(&mut harness.send, MockBehaviour::Large, 1).await;
        let header = response(&mut harness.recv).await;
        assert!(!header.error, "got: {header:?}");
        let mut payload = vec![0u8; header.size_or_status as usize];
        harness
            .recv
            .read_exact(&mut payload)
            .await
            .expect("Failed to read the answer");
        assert!(payload.iter().all(|&byte| byte == LARGE_BYTE));
    }

    #[tokio::test]
    async fn answers_to_a_client_that_accepts_marked_frames_are_marked() {
        let (_immutable_store, _mutable_store, execution) =
            test_store_create().await.expect("Failed to create store");
        lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
            let mut harness = serve_mock(true, None).await;

            read_large_answer(&mut harness).await;

            assert!(harness.connection.stats().frame_rx.marked_stream > 0);
        }))
        .await
        .expect("Test task failed");
    }

    #[tokio::test]
    async fn answers_to_a_client_that_predates_marked_frames_are_plain() {
        let (_immutable_store, _mutable_store, execution) =
            test_store_create().await.expect("Failed to create store");
        lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
            let mut harness = serve_mock(false, None).await;

            read_large_answer(&mut harness).await;

            let stats = harness.connection.stats();
            assert_eq!(stats.frame_rx.marked_stream, 0);
            assert!(stats.frame_rx.stream > 0);
        }))
        .await
        .expect("Test task failed");
    }

    /// Writes a request whose payload spans packets, with its second half marked as the start of
    /// a message, to a server with `held_limits`, and checks that the server closes the connection
    /// with [`MARK_INSIDE_MESSAGE_CLOSE_CODE`]. The frame before the false mark begins inside the
    /// request, so it ends at the mark, which begins a marked frame of its own.
    async fn assert_a_mark_inside_a_request_closes_the_connection(held_limits: Option<HeldLimits>) {
        let (_immutable_store, _mutable_store, execution) =
            test_store_create().await.expect("Failed to create store");
        lore_spawn!(LORE_CONTEXT.scope(execution.clone(), async move {
            let mut harness = serve_mock(true, held_limits).await;
            start_reading(&mut harness.send, &mut harness.recv).await;
            let payload = vec![0u8; MOCK_MAX_CHUNK];
            let mut chunks = [
                Bytes::copy_from_slice(
                    &CommandHeader::new(MockBehaviour::Echo.opcode(), 2, MOCK_MAX_CHUNK).to_bytes(),
                ),
                Bytes::copy_from_slice(&payload[..MOCK_MAX_CHUNK / 2]),
                Bytes::copy_from_slice(&payload[MOCK_MAX_CHUNK / 2..]),
            ];

            let written = harness
                .send
                .write_message_chunks(&mut chunks, [0, 2].into_iter())
                .await
                .expect("Failed to write the request");
            assert_eq!(written.chunks, chunks.len(), "the request fits the window");

            let closed = tokio::time::timeout(LOOPBACK_BUDGET, harness.connection.closed())
                .await
                .expect("The connection was not closed in time");
            let ConnectionError::ApplicationClosed(close) = closed else {
                panic!("expected an application close, got: {closed:?}");
            };
            assert_eq!(
                close.error_code,
                VarInt::from_u32(MARK_INSIDE_MESSAGE_CLOSE_CODE)
            );
        }))
        .await
        .expect("Test task failed");
    }

    #[tokio::test]
    async fn a_mark_inside_a_request_closes_the_connection() {
        assert_a_mark_inside_a_request_closes_the_connection(None).await;
    }

    #[tokio::test]
    async fn a_mark_inside_a_request_closes_the_connection_under_held_caps() {
        assert_a_mark_inside_a_request_closes_the_connection(Some(UNREACHED_HELD_LIMITS)).await;
    }
}
