// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use ::quinn::ClosedStream;
use ::quinn::ReadError;
use ::quinn::ReadExactError;
use ::quinn::RecvStream;
use ::quinn::SendStream;
use async_trait::async_trait;
use bytes::Bytes;
use lore_transport::quic::QuicErrorStatus;
use lore_transport::quic::QuicOpCode;
use lore_transport::quic::QuicServiceError;
use lore_transport::quic::command_header::COMMAND_HEADER_SIZE;
use lore_transport::quic::command_header::CommandHeader;
use thiserror::Error;
use tracing::Span;
use tracing::debug;
use tracing::info;
use tracing::warn;

use crate::protocol::attribute_map::AttributeMap;
use crate::quic::quinn::service_store::StreamDataHandlerBuilder;

pub mod client_monitor;
pub mod initial_cwnd;
pub mod quinn;
pub mod replication_store_service;
pub mod storage_service;
pub mod storage_service_v4;
pub mod stream_handler;
#[cfg(not(feature = "test-util"))]
mod stream_observer;
#[cfg(feature = "test-util")]
pub mod stream_observer;

#[derive(Error, Debug)]
pub enum StreamHandlerError {
    #[error("Error reading from stream")]
    Failed,
    #[error("Failed to read from stream: {0}")]
    StreamReadError(ReadError),
    #[error("Failed to read from stream: {0}")]
    InsufficientHeaderBytes(ReadExactError),
    #[error("Bad header on stream: {0:?}")]
    BadHeader(CommandHeader),
    #[error("Reached end of stream, expected {1} bytes, read {0}")]
    EndOfStream(usize, usize),
    #[error("Stream operation failed: {0}")]
    UnknownStream(ClosedStream),
}

#[async_trait]
pub trait StreamDataHandler: Send + Sync + 'static {
    /// For handling data from stream-based streams (i.e. Quinn).
    async fn handle_stream(
        &self,
        recv: &mut RecvStream,
        send: SendStream,
    ) -> Result<(), StreamHandlerError>;

    /// For closing Quinn streams
    async fn close(
        &self,
        recv: &mut RecvStream,
        error_code: Option<u32>,
    ) -> Result<(), StreamHandlerError>;
}

/// This trait knows how to provide a `QuicService` for a given protocol name
/// and what protocols are supported by the server
pub trait StreamHandlerFactory: Send + Sync + 'static {
    /// All the ALPNs that have a known/allowed `QuicService`
    fn supported_protocols(&self) -> Vec<String>;

    /// Returns the builder that can make a `QuicService` backed `StreamDataHandler`
    /// for the given protocol name, or None if the protocol is not supported
    fn get_stream_handler_builder(
        &self,
        protocol: &str,
    ) -> Option<(&&'static str, &StreamDataHandlerBuilder)>;

    fn name(&self) -> &'static str {
        "Unknown StreamHandlerFactory"
    }
}

/// Milliseconds one response spent in a part of its delivery, such as waiting for its stream or
/// arriving. Fine-grained below a millisecond, where a response on a nearby, uncongested path
/// finishes.
///
/// Shared by both ends of a connection, so that a server's write can be read against the
/// client's receipt.
pub(crate) const RESPONSE_DURATION_MS_BUCKETS: &[f64] = &[
    0.1, 0.25, 0.5, 1., 2., 5., 10., 20., 50., 100., 200., 500., 1_000., 2_000., 5_000., 10_000.,
];

/// Round trip boundaries in milliseconds, from same-region sub-millisecond up to a cross-region
/// tail of two seconds.
///
/// Shared by the statistics either end of a connection reports, so that a distribution taken by
/// the side that dialled can be read against the one taken by the side that accepted.
pub(crate) const RTT_MS_BUCKETS: &[f64] = &[
    1., 2., 5., 10., 20., 50., 100., 150., 200., 250., 300., 400., 500., 750., 1000., 1500., 2000.,
];

/// Congestion window boundaries in bytes, from roughly one packet through 128 MB in doubling
/// steps. Shared for the same reason as [`RTT_MS_BUCKETS`].
pub(crate) const CWND_BYTES_BUCKETS: &[f64] = &[
    1_200.,
    2_400.,
    4_800.,
    10_000.,
    20_000.,
    50_000.,
    100_000.,
    250_000.,
    500_000.,
    1_000_000.,
    2_000_000.,
    5_000_000.,
    10_000_000.,
    25_000_000.,
    50_000_000.,
    100_000_000.,
    128_000_000.,
];

/// Names the QUIC service a metric describes.
///
/// Shared by everything recording one, so that the connection statistics and the request
/// statistics stay joinable on it.
#[lore_macro::test_pub]
pub(crate) const SERVICE_LABEL_KEY: &str = "quic_service_name";

/// Sentinel rendered into a per-RPC span field when the value is not present.
pub const NO_CONNECTION_ID: &str = "<no_connection_id>";
pub const NO_REPOSITORY_ID: &str = "<no_repository_id>";
pub const NO_CORRELATION_ID: &str = "<no_correlation_id>";
pub const NO_USER_ID: &str = "<no_user_id>";
/// Recorded when the client never sent a `ClientIdentify` message. Distinct from the `<unknown>`
/// that `ClientIdentify::apply` records, which means the client did identify itself but its agent
/// matched no allow-list pattern.
///
/// Span fields and metric labels spell absence differently: spans use this, metrics use
/// `lore_telemetry::user_agent_filter::USER_AGENT_NONE`. The gRPC transport already splits them
/// the same way, so the two are not interchangeable.
pub const NO_USER_AGENT: &str = "<no_user_agent>";

/// A QUIC service  implementation for use with the `StreamDataHandler` scaffolding.
/// From a high level, the service implementation takes input bytes from the stream and either
/// returns response bytes or an error status to be sent back to the client.
/// `ParsedRequestType` - the concrete message type the Protocol expects
/// `RequestParseErrorType` - error raised when parsing fails. This concrete type is only used for tracing
/// `RequestHandlerError` implementation specific errors that arise from handling errors.
#[async_trait]
pub trait QuicService: Send + Sync + 'static {
    type ParsedRequestType: std::fmt::Debug + Send + Sync + 'static;
    type RequestParseErrorType: std::error::Error + Send + Sync + 'static;
    type RequestHandlerError: std::error::Error + Send + Sync + 'static;

    /// For observability, what is the name of this service?
    fn get_service_name_label(&self) -> &'static str;

    /// Given the command header and payload bytes, parse into a concrete request.
    fn parse_request_bytes(
        &self,
        header: &CommandHeader,
        bytes: Bytes,
    ) -> Result<Self::ParsedRequestType, Self::RequestParseErrorType>;

    /// Given this concrete request for this protocol, carry out the request.
    /// Will return the response bytes for success
    async fn run_request_handler(
        &self,
        context: Arc<AttributeMap>,
        request: Self::ParsedRequestType,
    ) -> Result<Vec<Bytes>, Self::RequestHandlerError>;

    /// For observability, what is the opcode for this command ID?
    fn command_to_metrics_label(&self, opcode: QuicOpCode) -> &'static str;

    /// If the protocol request handling results in an error, how should this error be represented?
    fn transform_protocol_error(&self, error: &Self::RequestHandlerError) -> ProtocolErrorInfo;

    fn max_chunk_size(&self) -> usize;

    /// The size of the command header for this protocol version.
    fn header_size(&self) -> usize {
        COMMAND_HEADER_SIZE
    }

    /// Whether the connection `context` describes has passed this service's authorization.
    /// Defaults to `true`, for a service with no authorization step.
    fn connection_authorized(&self, _context: &AttributeMap) -> bool {
        true
    }

    /// Build the per-RPC `OTel` root span for an inbound opcode. Each service
    /// is responsible for sourcing its own repo / correlation / user / connection
    /// identifiers — replication reads them off the parsed `message`, while v0
    /// and v4 storage read them from per-connection or per-session state in
    /// `context`.
    fn build_request_span(
        &self,
        header: &CommandHeader,
        message: &Self::ParsedRequestType,
        context: &Arc<AttributeMap>,
    ) -> Span;
}

/// Describes how a protocol error should be represented to the client and observed.
pub struct ProtocolErrorInfo {
    /// The `QuicErrorStatus` to send back to the client.
    pub response_error_code: QuicErrorStatus,
    /// A label for observability on how this error should be recorded.
    pub message_handle_label: &'static str,
    /// Should this error be treated as an internal error?
    pub is_internal_error: bool,
    /// Whether this error is interesting from a server-side logging perspective.
    pub is_appropriate_for_logging: bool,
}

// todo(plockhart) differentiate this label value and add to alerting rules
const HANDLE_MESSAGE_TIMEOUT_LABEL_VALUE: &str = "SlowDown";

impl ProtocolErrorInfo {
    /// A handler that ran past its time, answered `SlowDown`.
    pub fn timed_out() -> Self {
        Self {
            response_error_code: QuicServiceError::SlowDown as QuicErrorStatus,
            message_handle_label: HANDLE_MESSAGE_TIMEOUT_LABEL_VALUE,
            is_internal_error: true,
            is_appropriate_for_logging: true,
        }
    }

    /// Logs the failure of the request `header` names: an internal error at warn and a user's at
    /// info, or either at debug when the error is not appropriate for logging.
    pub fn log(&self, header: &CommandHeader) {
        let label = self.message_handle_label;
        let code = self.response_error_code;
        match (self.is_appropriate_for_logging, self.is_internal_error) {
            (true, true) => {
                warn!(command_header = ?header, handler_error_label = label, response_error_code = code, "internal error handling message");
            }
            (true, false) => {
                info!(command_header = ?header, handler_error_label = label, response_error_code = code, "non-internal error handling message");
            }
            (false, true) => {
                debug!(command_header = ?header, handler_error_label = label, response_error_code = code, "internal error handling message");
            }
            (false, false) => {
                debug!(command_header = ?header, handler_error_label = label, response_error_code = code, "non-internal error handling message");
            }
        }
    }
}

/// Compiled for `integration_tests` too, so the suite can stand up a real QUIC storage server.
#[cfg(any(feature = "test-util", feature = "integration_tests"))]
pub mod tests {
    use std::env;
    use std::path::PathBuf;
    use std::sync::Arc;

    use bytes::Bytes;
    use bytes::BytesMut;
    use lore_storage::ImmutableStore;
    use lore_storage::MutableStore;
    use lore_transport::quic::client::ServiceClient;

    use crate::authnz::repository_authorizer::AllowAllRepositoryAuthorizer;
    use crate::protocol::attribute_map::AttributeMap;
    use crate::quic::StreamHandlerFactory;
    use crate::quic::quinn::service_store::ServiceStore;
    use crate::quic::quinn::service_store::StreamDataHandlerBuilder;
    use crate::quic::replication_store_service::client::ReplicationStoreClient;
    use crate::quic::replication_store_service::server::ReplicationStoreService;
    use crate::quic::storage_service::StorageService;
    use crate::quic::storage_service_v4::StorageServiceV4;
    use crate::quic::stream_handler::AdmissionLimits;
    use crate::quic::stream_handler::StreamHandler;

    pub fn collapse_bytes_with_skip(chunks: &[Bytes], num_to_skip: usize) -> Bytes {
        let mut bytes = BytesMut::with_capacity(chunks.len() - 1);
        chunks
            .iter()
            .skip(num_to_skip)
            .for_each(|b| bytes.extend_from_slice(b));

        bytes.freeze()
    }

    pub fn collapse_bytes_without_header(chunks: &[Bytes]) -> Bytes {
        // first byte is the command header
        collapse_bytes_with_skip(chunks, 1)
    }

    pub fn collapse_bytes(chunks: &[Bytes]) -> Bytes {
        collapse_bytes_with_skip(chunks, 0)
    }

    pub fn test_data_path() -> PathBuf {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("protocol")
            .join("test_data");
        println!("Test data path: {}", path.display());
        assert!(
            path.exists(),
            "Test data directory does not exist: {}",
            path.display()
        );
        path
    }

    pub fn server_certs() -> anyhow::Result<(PathBuf, PathBuf, PathBuf)> {
        let path = test_data_path();
        let cert = path.join("test_cert.pem");
        let key = path.join("test_key.pem");
        let ca = path.join("test_ca.pem");
        println!(
            "Server certs: cert={}, key={}, ca={}",
            cert.display(),
            key.display(),
            ca.display()
        );
        Ok((cert, key, ca))
    }

    /// Per-connection contexts handed out by a `TestHandlerFactory`, in the order the server
    /// accepted the connections.
    pub type ObservedContexts = Arc<parking_lot::Mutex<Vec<Arc<AttributeMap>>>>;

    pub struct TestHandlerFactory {
        service_store: ServiceStore,
        contexts: ObservedContexts,
    }

    pub const TEST_PROTOCOL: &str = "test/0.2";
    pub const TEST_PROTOCOL_V4: &str = "lore-storage/0.4";

    /// Requests each stream of a [`TestHandlerFactory::new`] server handles at once.
    pub const TEST_PROCESS_LIMIT: usize = 100;

    impl TestHandlerFactory {
        pub fn new(
            immutable_store: Arc<dyn ImmutableStore>,
            mutable_store: Arc<dyn MutableStore>,
        ) -> Self {
            Self::with_process_limit(immutable_store, mutable_store, TEST_PROCESS_LIMIT)
        }

        /// [`Self::new`], handling `process_limit` requests on each stream at once.
        pub fn with_process_limit(
            immutable_store: Arc<dyn ImmutableStore>,
            mutable_store: Arc<dyn MutableStore>,
            process_limit: usize,
        ) -> Self {
            let contexts: ObservedContexts = Arc::default();
            let mut service_store = ServiceStore::default();
            {
                let immutable_store = immutable_store.clone();
                let mutable_store = mutable_store.clone();
                let contexts = contexts.clone();
                service_store.add_service(
                    TEST_PROTOCOL,
                    Box::new(move |context: Arc<AttributeMap>| {
                        contexts.lock().push(context.clone());
                        let storage_protocol = StorageService::new(
                            Arc::new(crate::auth::jwt::TokenVerification::Ignore),
                            Arc::new(AllowAllRepositoryAuthorizer),
                            immutable_store.clone(),
                            immutable_store.clone(),
                            mutable_store.clone(),
                        );
                        Box::new(StreamHandler::new(
                            Arc::new(storage_protocol),
                            context,
                            AdmissionLimits {
                                process_limit,
                                inflight_limit: 800,
                                handler_timeout: None,
                                permit_timeout: None,
                                slow_send_threshold: None,
                            },
                        ))
                    }),
                );
            }
            {
                let immutable_store = immutable_store.clone();
                let mutable_store = mutable_store.clone();
                let contexts = contexts.clone();
                service_store.add_service(
                    TEST_PROTOCOL_V4,
                    Box::new(move |context: Arc<AttributeMap>| {
                        contexts.lock().push(context.clone());
                        let v4_service = StorageServiceV4::new(
                            Arc::new(crate::auth::jwt::TokenVerification::Ignore),
                            Arc::new(AllowAllRepositoryAuthorizer),
                            immutable_store.clone(),
                            immutable_store.clone(),
                            mutable_store.clone(),
                            Arc::new(lore_telemetry::user_agent_filter::UserAgentFilter::default()),
                            crate::protocol::storage::session::SessionMap::default(),
                            Arc::new(crate::hooks::HookDispatcher::empty()),
                        );
                        Box::new(StreamHandler::new(
                            Arc::new(v4_service),
                            context,
                            AdmissionLimits {
                                process_limit,
                                inflight_limit: 800,
                                handler_timeout: None,
                                permit_timeout: None,
                                slow_send_threshold: None,
                            },
                        ))
                    }),
                );
            }
            {
                let immutable_store = immutable_store.clone();
                let contexts = contexts.clone();
                service_store.add_service(
                    ReplicationStoreClient::ALPN,
                    Box::new(move |context: Arc<AttributeMap>| {
                        contexts.lock().push(context.clone());
                        let service = ReplicationStoreService::new(
                            immutable_store.clone(),
                            immutable_store.clone(),
                            Arc::new(lore_telemetry::user_agent_filter::UserAgentFilter::default()),
                        );
                        Box::new(StreamHandler::new(
                            Arc::new(service),
                            context,
                            AdmissionLimits {
                                process_limit,
                                inflight_limit: 800,
                                handler_timeout: None,
                                permit_timeout: None,
                                slow_send_threshold: None,
                            },
                        ))
                    }),
                );
            }
            Self {
                service_store,
                contexts,
            }
        }

        /// Handle onto the contexts this factory will hand to its stream handlers. Take it before
        /// moving the factory into a server; the handle stays valid afterwards.
        pub fn observed_contexts(&self) -> ObservedContexts {
            self.contexts.clone()
        }
    }

    impl StreamHandlerFactory for TestHandlerFactory {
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
}
