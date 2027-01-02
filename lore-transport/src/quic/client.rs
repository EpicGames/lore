// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::future::Future;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use std::net::SocketAddr;
use std::net::ToSocketAddrs;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;
use std::time::Duration;
use std::time::Instant;

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use futures::TryFutureExt;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use lore_base::error::Disconnected;
use lore_base::error::NotAuthorized;
use lore_base::lore_debug;
use lore_base::lore_error;
use lore_base::lore_info;
use lore_base::lore_spawn_net_nocontext;
use lore_base::lore_trace;
use lore_base::lore_warn;
use lore_error_set::prelude::*;
use quinn::AckFrequencyConfig;
use quinn::IdleTimeout;
use quinn::VarInt;
use quinn::congestion;
use quinn::crypto::rustls::QuicClientConfig;
use thiserror::Error;
use tokio::sync::RwLock;
use tokio::sync::Semaphore;
use tokio::sync::SemaphorePermit;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use url::Url;

use super::MAX_RTT_MS;
use super::PACKET_THRESHOLD;
use super::QuicClientError;
use super::QuicOpCode;
use super::TIME_THRESHOLD;
use super::command_header::CommandHeader;
use super::frame_queue::FrameChunks;
use super::frame_queue::FrameQueue;
use super::frame_queue::TakenBack;
use super::response_observer::ResponseObserver;
use super::response_observer::ResponseObserverSlot;
use super::response_reader::PendingCommands;
use super::response_reader::PendingResultSender;
use super::response_reader::ResponseReader;
use super::response_reader::shows_frame_written;
use crate::connection::RECONNECT_MAX_ATTEMPTS;
use crate::connection::RECONNECT_MAX_DELAY;
use crate::connection::RECONNECT_START_DELAY;
use crate::connection::authenticates_server;
use crate::error::ProtocolError;
use crate::tls::client_root_store;
use crate::tls::load_certs;
use crate::tls::load_private_key;

pub const STREAM_COUNT: u32 = 8;
pub const PRIORITY_STREAM_COUNT: u32 = 2;

/// Configuration for establishing a QUIC connection to a remote endpoint.
#[derive(Clone, Debug)]
pub struct EndpointConfig {
    pub remote_url: String,
    pub default_port: u16,
    /// When `Some`, used as the `server_name` argument to `quinn::Endpoint::connect`
    /// instead of the URL host. This enables connections to IP-addressed peers (from
    /// topology) to present the correct server name for TLS validation.
    pub sni_override: Option<String>,
}

const IDLE_TIMEOUT_MS: u32 = 30000;
/// How long the remainder of a dropped frame may take to write before its stream is reset: as long
/// as the connection may go without hearing from its peer.
const FINISH_FRAME_TIMEOUT: Duration = Duration::from_millis(IDLE_TIMEOUT_MS as u64);
/// A test's [`FINISH_FRAME_TIMEOUT`] in milliseconds, or `0` for none.
#[cfg(feature = "test-util")]
static FINISH_FRAME_TIMEOUT_MS: AtomicU64 = AtomicU64::new(0);

/// Makes the remainder of every dropped frame wait at most `timeout` before its stream is reset,
/// in place of [`FINISH_FRAME_TIMEOUT`], or the default again with `None`.
#[cfg(feature = "test-util")]
pub fn set_finish_frame_timeout(timeout: Option<Duration>) {
    FINISH_FRAME_TIMEOUT_MS.store(
        timeout.map_or(0, |timeout| timeout.as_millis() as u64),
        Ordering::Relaxed,
    );
}

/// The remote URLs a test made this client connect to as a peer that predates marked stream
/// frames ([`connect_without_marked_stream_frames`]).
#[cfg(feature = "test-util")]
static PLAIN_STREAM_FRAME_REMOTES: parking_lot::Mutex<Vec<String>> =
    parking_lot::Mutex::new(Vec::new());

/// How many [`PlainStreamFrames`] guards are alive, read without the lock of
/// [`PLAIN_STREAM_FRAME_REMOTES`].
#[cfg(feature = "test-util")]
static PLAIN_STREAM_FRAME_GUARDS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Makes every connection to `remote_url` made while the returned guard lives accept no marked
/// stream frames, as a client that predates them, so that the server sends it plain stream frames
/// and it sends plain ones too.
#[cfg(feature = "test-util")]
pub fn connect_without_marked_stream_frames(remote_url: &str) -> PlainStreamFrames {
    PLAIN_STREAM_FRAME_REMOTES
        .lock()
        .push(remote_url.to_string());
    PLAIN_STREAM_FRAME_GUARDS.fetch_add(1, Ordering::Release);
    PlainStreamFrames(remote_url.to_string())
}

/// Whether a test made connections to `remote_url` accept no marked stream frames
/// ([`connect_without_marked_stream_frames`]); `false` at once where no guard is alive.
#[cfg(feature = "test-util")]
fn connects_without_marked_stream_frames(remote_url: &str) -> bool {
    PLAIN_STREAM_FRAME_GUARDS.load(Ordering::Relaxed) != 0
        && PLAIN_STREAM_FRAME_REMOTES
            .lock()
            .iter()
            .any(|remote| remote == remote_url)
}

/// Keeps the connections to its remote URL from accepting marked stream frames until dropped
/// ([`connect_without_marked_stream_frames`]).
#[cfg(feature = "test-util")]
#[must_use]
pub struct PlainStreamFrames(String);

#[cfg(feature = "test-util")]
impl Drop for PlainStreamFrames {
    fn drop(&mut self) {
        let mut remotes = PLAIN_STREAM_FRAME_REMOTES.lock();
        if let Some(index) = remotes.iter().position(|remote| *remote == self.0) {
            remotes.swap_remove(index);
        }
        drop(remotes);
        PLAIN_STREAM_FRAME_GUARDS.fetch_sub(1, Ordering::Release);
    }
}

fn finish_frame_timeout() -> Duration {
    #[cfg(feature = "test-util")]
    if let ms @ 1.. = FINISH_FRAME_TIMEOUT_MS.load(Ordering::Relaxed) {
        return Duration::from_millis(ms);
    }
    FINISH_FRAME_TIMEOUT
}
const KEEP_ALIVE_MS: u64 = 500;
const HANDSHAKE_TIMEOUT_SECS: u64 = 5;
const HAPPY_EYEBALLS_DELAY_MS: u64 = 250;
#[lore_macro::test_pub]
const HAPPY_EYEBALLS_MAX_IN_FLIGHT: usize = 10;
pub const DEFAULT_EXPECTED_RTT_MS: u64 = 100;
/// The UDP receive buffer a QUIC socket asks for, client or server. Linux allocates twice the request,
/// 1 MiB, which is intended. Its default of 208 KiB holds under half a millisecond of a 5 Gbit/s
/// transfer, and every datagram that arrives while it is full is lost.
pub const RECEIVE_BUFFER_BYTES: usize = 512 * 1024;

#[derive(Clone, Debug)]
pub struct ClientCerts {
    pub cert_file: PathBuf,
    pub pkey_file: PathBuf,
}

#[derive(Clone, Debug)]
pub struct CertificateSettings {
    // if the server is using a custom CA, clients can pass the file here
    pub custom_ca: Option<PathBuf>,
    // if clients should send certs, otherwise no certs are sent
    pub client: Option<ClientCerts>,
}

/// Statistics about UDP datagrams transmitted or received on a connection
pub struct UdpStats {
    /// The number of UDP datagrams observed
    pub datagrams: u64,
    /// The total bytes transferred inside UDP datagrams
    pub bytes: u64,
    /// The number of I/O operations executed (may be less than `datagrams` with GSO/GRO)
    pub ios: u64,
}

/// Number of frames transmitted or received, by frame type
pub struct FrameStats {
    pub data_blocked: u64,
    pub stream_data_blocked: u64,
    pub streams_blocked_bidi: u64,
    pub streams_blocked_uni: u64,
    pub max_data: u64,
    pub max_stream_data: u64,
    pub max_streams_bidi: u64,
    pub stream: u64,
    pub reset_stream: u64,
}

/// Statistics related to the current transmission path
pub struct PathStats {
    /// Current best estimate of this connection's latency (round-trip-time)
    pub rtt: Duration,
    /// Current congestion window of the connection in bytes
    pub cwnd: u64,
    /// Cumulative congestion events on the connection
    pub congestion_events: u64,
    /// Cumulative packets lost on this path
    pub lost_packets: u64,
    /// Cumulative bytes lost on this path
    pub lost_bytes: u64,
    /// Cumulative packets sent on this path
    pub sent_packets: u64,
    /// Number of black holes detected on the path
    pub black_holes_detected: u64,
    /// Largest UDP payload size the path currently supports
    pub current_mtu: u16,
}

/// Connection statistics, decoupled from the underlying QUIC implementation.
pub struct ConnectionStats {
    /// Statistics about UDP datagrams transmitted
    pub udp_tx: UdpStats,
    /// Statistics about UDP datagrams received
    pub udp_rx: UdpStats,
    /// Statistics about frames transmitted
    pub frame_tx: FrameStats,
    /// Statistics about frames received
    pub frame_rx: FrameStats,
    /// Statistics related to the current transmission path
    pub path: PathStats,
}

impl From<quinn::ConnectionStats> for ConnectionStats {
    fn from(s: quinn::ConnectionStats) -> Self {
        Self {
            udp_tx: UdpStats {
                datagrams: s.udp_tx.datagrams,
                bytes: s.udp_tx.bytes,
                ios: s.udp_tx.ios,
            },
            udp_rx: UdpStats {
                datagrams: s.udp_rx.datagrams,
                bytes: s.udp_rx.bytes,
                ios: s.udp_rx.ios,
            },
            frame_tx: FrameStats {
                data_blocked: s.frame_tx.data_blocked,
                stream_data_blocked: s.frame_tx.stream_data_blocked,
                streams_blocked_bidi: s.frame_tx.streams_blocked_bidi,
                streams_blocked_uni: s.frame_tx.streams_blocked_uni,
                max_data: s.frame_tx.max_data,
                max_stream_data: s.frame_tx.max_stream_data,
                max_streams_bidi: s.frame_tx.max_streams_bidi,
                stream: s.frame_tx.stream,
                reset_stream: s.frame_tx.reset_stream,
            },
            frame_rx: FrameStats {
                data_blocked: s.frame_rx.data_blocked,
                stream_data_blocked: s.frame_rx.stream_data_blocked,
                streams_blocked_bidi: s.frame_rx.streams_blocked_bidi,
                streams_blocked_uni: s.frame_rx.streams_blocked_uni,
                max_data: s.frame_rx.max_data,
                max_stream_data: s.frame_rx.max_stream_data,
                max_streams_bidi: s.frame_rx.max_streams_bidi,
                stream: s.frame_rx.stream,
                reset_stream: s.frame_rx.reset_stream,
            },
            path: PathStats {
                rtt: s.path.rtt,
                cwnd: s.path.cwnd,
                congestion_events: s.path.congestion_events,
                lost_packets: s.path.lost_packets,
                lost_bytes: s.path.lost_bytes,
                sent_packets: s.path.sent_packets,
                black_holes_detected: s.path.black_holes_detected,
                current_mtu: s.path.current_mtu,
            },
        }
    }
}

/// The congestion controller of a QUIC connection, which paces what its own end sends.
/// Configuration names it `bbr` or `cubic`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CongestionAlgorithm {
    #[default]
    Bbr,
    Cubic,
}

impl CongestionAlgorithm {
    /// The quinn controller factory for this algorithm, seeding its congestion window with
    /// `initial_window` when given. `send_window` is the connection's send window, which caps the
    /// BBR window.
    pub fn controller_factory(
        self,
        initial_window: Option<u64>,
        send_window: u64,
    ) -> Arc<dyn congestion::ControllerFactory + Send + Sync + 'static> {
        match self {
            CongestionAlgorithm::Bbr => {
                let mut bbr = congestion::BbrConfig::default();
                if let Some(cwnd) = initial_window {
                    bbr.initial_window(cwnd);
                }
                // quinn never has more than the send window unacknowledged, so a larger
                // congestion window would only raise the pacing rate.
                bbr.max_window(send_window);
                Arc::new(bbr)
            }
            CongestionAlgorithm::Cubic => {
                let mut cubic = congestion::CubicConfig::default();
                if let Some(cwnd) = initial_window {
                    cubic.initial_window(cwnd);
                }
                Arc::new(cubic)
            }
        }
    }
}

#[derive(Clone)]
pub struct TransportConfig {
    pub max_bytes_bandwidth_per_second: u64,
    pub expected_rtt_ms: u64,
    pub congestion_algorithm: CongestionAlgorithm,
    /// Warm-start hint for Congestion Algorithms: seed the initial congestion window
    pub initial_cwnd: Option<u64>,
}

/// When working within a QUIC connection, these are the opportunities
/// for any authentication/authorization to occur. Errors raised will be mapped to `QuicClientError`
/// by the generic client logic
#[async_trait]
pub trait AuthAdapter: Send + Sync {
    type ErrorType: std::error::Error + Send + Sync;

    /// Called when first establishing the QUIC connection. See this as an opportunity
    /// to fail early and vocally if authentication/authorization is not correct
    async fn initial_authorize(
        &self,
        connection: Arc<QuicConnection>,
    ) -> Result<(), Self::ErrorType>;

    /// After previously successfully establishing a connection, this is the
    /// authentication/authorization logic that runs if we need to reestablish a connection.
    /// Since it was proven previously that a connection is possible, and we have correct
    /// credentials, this logic and its failures  should be seen as more background/benign.
    async fn reconnect_authorize(
        &self,
        connection: Arc<QuicConnection>,
    ) -> Result<(), QuicClientError>;

    /// The certs to provide when establishing the QUIC connection
    fn client_certs(&self) -> CertificateSettings;
}

/// When interacting with a QUIC server, these are the required functionality
/// a QUIC client should provide to use the QUIC client scaffolding
pub trait ServiceClient: Send + Sync {
    const ALPN: &'static str;
    const DEFAULT_PORT: u16;

    /// Concrete type that represents what opcodes can be sent
    type RequestType: Into<QuicOpCode> + Copy + Send;
    /// The concrete error types that `QuicClientError` can be converted into, when receiving
    /// error responses from the Server
    type ErrorType: std::error::Error + Send + Sync;

    /// Rate limiting message throughput
    fn acquire_command_permit(&self) -> impl Future<Output = Option<SemaphorePermit<'_>>> + Send;

    /// The underlying QUIC connection being used by this client
    fn quic(&self) -> &Arc<QuicConnection>;

    /// The endpoint configuration for connecting to the remote server
    fn endpoint_config(&self) -> EndpointConfig;

    /// The ALPN to use when connecting to the server
    fn alpn(&self) -> &str;

    /// Given a failure to send request bytes under the given `RequestType`,
    /// convert this generic error into the `ServiceClient` error space.
    /// This logic is done within the send function rather than outside it
    /// to the keep the size of the future as small as possible
    fn map_send_error(
        &self,
        failed_request: Self::RequestType,
        error: SendWithReconnectError,
    ) -> Self::ErrorType;

    /// The implementation of how authentication/authorization is done by this client
    fn auth_adapter(&self) -> &Arc<dyn AuthAdapter<ErrorType = Self::ErrorType>>;

    /// Defines how the underlying quic connection is configured
    fn transport_config(&self) -> TransportConfig;

    /// Whether this client uses the v4 protocol (12-byte headers with `session_id`).
    /// Default is false (v2, 8-byte headers).
    fn v4_protocol(&self) -> bool {
        false
    }

    /// The session `session_id` names, as a `request_type` request carries it on this client's
    /// connection. The default sends every id on any connection, for a service whose server keeps
    /// no sessions per connection.
    fn bind_session(&self, request_type: Self::RequestType, session_id: u32) -> BoundSession {
        let _ = request_type;
        BoundSession::any(session_id)
    }

    /// Issues the session `session_id` names again on the current connection, once
    /// [`bind_session`](Self::bind_session) bound it to an earlier one or to none. It leaves the
    /// next `bind_session` naming the current connection, or fails: [`send_with_reconnect`] binds
    /// and sends again after it. The default does nothing, as the default `bind_session` binds no
    /// session to a connection.
    fn rebind_session(
        &self,
        request_type: Self::RequestType,
        session_id: u32,
    ) -> impl Future<Output = Result<(), Self::ErrorType>> + Send {
        let _ = (request_type, session_id);
        std::future::ready(Ok(()))
    }
}

/// A session id as a command carries it, and the generation of the connection the server issued it
/// on ([`QuicConnection::generation`]). A server numbers each connection's sessions from 1, so an
/// id from one connection names another session or none on the next, and a command is written
/// only on the connection whose generation it names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoundSession {
    pub id: u32,
    pub generation: u32,
}

/// The generation of a [`BoundSession`] whose id no connection's sessions hold, sent on any
/// connection.
const ANY_GENERATION: u32 = u32::MAX;

/// The generation of a [`BoundSession`] bound to no connection, written on none.
pub(crate) const NO_GENERATION: u32 = u32::MAX - 1;

impl BoundSession {
    /// `id`, sent on any connection.
    pub const fn any(id: u32) -> Self {
        Self {
            id,
            generation: ANY_GENERATION,
        }
    }

    /// The session packed in one word, the generation in the high half.
    pub(crate) const fn pack(self) -> u64 {
        ((self.generation as u64) << 32) | self.id as u64
    }

    /// The session [`pack`](Self::pack) packed.
    pub(crate) const fn unpack(packed: u64) -> Self {
        Self {
            id: packed as u32,
            generation: (packed >> 32) as u32,
        }
    }
}

struct QuicQuinnConnection {
    connection: quinn::Connection,
    writer: Vec<StreamWriter>,
    reader: Vec<ResponseReader>,
}

/// The way to the task that writes a stream ([`write_stream`]): the channel a command queues its
/// frame on, and what the task shares with the commands it writes for.
struct StreamWriter {
    frames: mpsc::UnboundedSender<QueuedFrame>,
    stream: Arc<StreamShared>,
}

impl QuicQuinnConnection {
    /// Adds the stream of `quic` whose halves are `send` and `recv`, with a task that writes the
    /// frames queued for it and a reader of its answers.
    fn push_stream(
        &mut self,
        send: quinn::SendStream,
        recv: quinn::RecvStream,
        quic: &QuicConnection,
    ) {
        let pending = Arc::new(PendingCommands::new(quic.response_observer.clone()));
        let stream_index = self.reader.len();
        self.reader.push(ResponseReader::new(
            recv,
            pending.clone(),
            quic.max_chunk_size,
            quic.last_recv.clone(),
            quic.created,
            quic.v4,
            self.connection.clone(),
            stream_index,
        ));
        let stream = Arc::new(StreamShared {
            queue: parking_lot::Mutex::default(),
            pending,
        });
        let (frames, queued) = mpsc::unbounded_channel();
        lore_spawn_net_nocontext!(write_stream(
            send,
            queued,
            stream.clone(),
            quic.stream_inflight.clone(),
            self.writer.len() as u8,
        ));
        self.writer.push(StreamWriter { frames, stream });
    }

    async fn close(&mut self) {
        let connection_id = self.connection.stable_id();
        lore_trace!(
            "QUIC connection {connection_id} stats: {:?}",
            self.connection.stats()
        );
        // Skip per-stream finish() + stopped() + reader.task.await. The server treats
        // CONNECTION_CLOSE(app, 0) as a graceful close (see is_graceful_close in
        // lore-server/src/quic/stream_handler.rs), so the stream-level FIN handshake
        // (1 RTT per stream) is unnecessary. Dropping the reader/writer vecs detaches
        // the reader and writer tasks; they exit promptly once the connection's close()
        // below terminates their streams.
        self.writer.clear();
        self.reader.clear();
        self.connection
            .close(quinn::VarInt::from(0u32), b"terminate");
        // Drive I/O until the close frame has been flushed to the peer. Without this,
        // the process can exit before the CONNECTION_CLOSE reaches the server, causing
        // server-side stream reads to surface as transport errors rather than normal close.
        self.connection.closed().await;
    }
}

pub struct QuicConnection {
    connection: RwLock<QuicQuinnConnection>,
    /// The generation of the connection `connection` holds, counted up each time a reconnect
    /// replaces it. Written only while `connection` is held for writing, so a command holding it
    /// for reading is written to the connection of the generation it reads.
    generation: AtomicU32,
    created: Instant,
    last_send: AtomicU64,
    last_recv: Arc<AtomicU64>,
    pub epoch: AtomicU32,
    max_reconnects: Option<u32>,
    reconnect_guard: Semaphore,
    counter: AtomicU32,
    pub stream_count: AtomicU32,
    stream_inflight: Arc<[AtomicU64; STREAM_COUNT as usize]>,
    max_chunk_size: usize,
    v4: bool,
    response_observer: ResponseObserverSlot,
}

impl QuicConnection {
    pub fn new(connection: quinn::Connection, max_chunk_size: usize) -> Self {
        Self::with_v4(connection, max_chunk_size, false)
    }

    pub fn with_v4(connection: quinn::Connection, max_chunk_size: usize, v4: bool) -> Self {
        QuicConnection {
            connection: RwLock::new(QuicQuinnConnection {
                connection,
                writer: vec![],
                reader: vec![],
            }),
            generation: AtomicU32::new(0),
            created: Instant::now(),
            last_send: AtomicU64::new(0),
            last_recv: Arc::new(AtomicU64::new(0)),
            epoch: AtomicU32::new(1),
            max_reconnects: None,
            reconnect_guard: Semaphore::new(1),
            counter: AtomicU32::new(0),
            stream_count: AtomicU32::new(0),
            stream_inflight: Arc::new(std::array::from_fn(|_| AtomicU64::new(0))),
            max_chunk_size,
            v4,
            response_observer: ResponseObserverSlot::default(),
        }
    }

    /// Reports every response the connection reads from now on to `observer`, including those on
    /// streams a reconnect opens. Returns `false`, leaving the first observer in place, when one
    /// is already set.
    pub fn observe_responses(&self, observer: Arc<dyn ResponseObserver>) -> bool {
        self.response_observer.set(observer).is_ok()
    }

    pub fn create_initial_stream(&self) -> impl Future<Output = Result<(), QuicClientError>> {
        /// The body of [`QuicConnection::create_initial_stream`].
        #[cfg_attr(debug_assertions, inline(never))]
        pub async fn create_initial_stream(this: &QuicConnection) -> Result<(), QuicClientError> {
            {
                let mut connection = this.connection.write().await;

                let (send, recv) = connection
                    .connection
                    .open_bi()
                    .await
                    .map_err(|_err| QuicClientError::StreamOpen)?;
                connection.push_stream(send, recv, this);
                lore_trace!("Created initial connect bidirectional stream");
            }

            Ok(())
        }
        create_initial_stream(self)
    }

    pub async fn has_streams(&self) -> bool {
        !self.connection.read().await.reader.is_empty()
    }

    /// The generation of the connection held now ([`BoundSession`]).
    pub(crate) fn generation(&self) -> u32 {
        self.generation.load(Ordering::Relaxed)
    }

    pub async fn close(&self) {
        let mut connection = self.connection.write().await;
        connection.close().await;
    }

    /// Close the QUIC connection immediately without waiting for streams to drain.
    /// Used in Drop to avoid blocking the runtime during shutdown.
    ///
    /// A read guard is enough, since `quinn::Connection::close` takes `&self`, so a
    /// concurrent reader does not cost the peer its close frame. The guard is still needed:
    /// a reconnect replaces the inner connection, so a handle cached outside the lock would
    /// close whichever connection had since been replaced.
    ///
    /// Nothing awaits the frame reaching the peer, because `Drop` cannot. It is still
    /// transmitted, because connections are closed before the runtimes are shut down and the
    /// endpoint driver is therefore live when this returns.
    pub fn close_immediate(&self) {
        if let Ok(connection) = self.connection.try_read() {
            connection
                .connection
                .close(quinn::VarInt::from(0u32), b"terminate");
        } else {
            // Unclosed, the peer keeps the session until its idle timeout expires.
            lore_warn!("QUIC connection busy on close, server not notified");
        }
    }

    pub fn set_max_reconnects(&mut self, max_reconnects: Option<u32>) {
        self.max_reconnects = max_reconnects;
    }

    pub async fn connection_stats(&self) -> ConnectionStats {
        self.connection.read().await.connection.stats().into()
    }

    /// The statistics of the connection held now, as quinn reports them.
    #[cfg(feature = "test-util")]
    pub async fn quinn_connection_stats(&self) -> quinn::ConnectionStats {
        self.connection.read().await.connection.stats()
    }

    /// The congestion controller the connection held now runs, as quinn reports it, or `None` for
    /// one that is neither algorithm.
    #[cfg(feature = "test-util")]
    pub async fn running_congestion_algorithm(&self) -> Option<CongestionAlgorithm> {
        let controller = self
            .connection
            .read()
            .await
            .connection
            .congestion_state()
            .into_any();
        if controller.is::<congestion::Bbr>() {
            Some(CongestionAlgorithm::Bbr)
        } else if controller.is::<congestion::Cubic>() {
            Some(CongestionAlgorithm::Cubic)
        } else {
            None
        }
    }

    /// Requests outstanding on each stream, as the stream selection sees them.
    pub fn stream_inflight(&self) -> [u64; STREAM_COUNT as usize] {
        std::array::from_fn(|stream| self.stream_inflight[stream].load(Ordering::Relaxed))
    }

    /// How many of the connection's streams have a reader that has stopped, or 0 while the
    /// connection is locked.
    #[cfg(feature = "test-util")]
    pub fn streams_ended(&self) -> usize {
        self.connection.try_read().map_or(0, |connection| {
            connection
                .reader
                .iter()
                .filter(|reader| reader.task.is_finished())
                .count()
        })
    }

    /// How many commands wait for their answer on any of the connection's streams.
    #[cfg(feature = "test-util")]
    pub async fn pending_commands(&self) -> usize {
        self.connection
            .read()
            .await
            .reader
            .iter()
            .map(ResponseReader::pending_commands)
            .sum()
    }

    /// Opens every stream the connection may have.
    #[cfg(feature = "test-util")]
    pub async fn open_streams(self: &Arc<Self>) -> Result<(), QuicClientError> {
        while self.stream_count.load(Ordering::Relaxed) < STREAM_COUNT {
            add_stream(self.clone()).await?;
        }
        Ok(())
    }

    /// Opens every stream the connection may have, then holds the writer of each, which takes no
    /// frame from its channel until the [`HeldWriters`] are dropped.
    #[cfg(feature = "test-util")]
    pub async fn hold_writers(self: &Arc<Self>) -> Result<HeldWriters, QuicClientError> {
        self.open_streams().await?;
        let streams: Vec<_> = self
            .connection
            .read()
            .await
            .writer
            .iter()
            .map(|writer| writer.stream.clone())
            .collect();
        for stream in &streams {
            stream.queue.lock().held = true;
        }
        Ok(HeldWriters(streams))
    }

    /// How many frames the writers of the connection's streams have taken from their channels and
    /// not yet written in full.
    #[cfg(feature = "test-util")]
    pub async fn queued_frames(&self) -> usize {
        self.connection
            .read()
            .await
            .writer
            .iter()
            .map(|writer| writer.stream.queue.lock().frames.len())
            .sum()
    }
}

/// The writers of a connection's streams, which [`QuicConnection::hold_writers`] holds until this
/// is dropped.
#[cfg(feature = "test-util")]
pub struct HeldWriters(Vec<Arc<StreamShared>>);

#[cfg(feature = "test-util")]
impl Drop for HeldWriters {
    fn drop(&mut self) {
        for stream in &self.0 {
            let mut queue = stream.queue.lock();
            queue.held = false;
            queue.wake();
        }
    }
}

#[derive(Debug, Error)]
pub enum SendWithReconnectError {
    #[error("Failed to acquire permit to run command")]
    PermitAcquire,
    #[error("QUIC Client Error: {0}")]
    ClientError(#[from] QuicClientError),
    #[error("Disconnected from server")]
    Disconnected,
    #[error("Reconnect to server failed")]
    ReconnectFailed,
}

#[error_set]
pub enum ReconnectError {
    Disconnected,
    NotAuthorized,
}

/// Send a command to the QUIC server, automatically reconnecting on transient failures.
///
/// Acquires a rate-limiting permit, binds the command's session to a connection
/// ([`ServiceClient::bind_session`]), sends the command via [`send_command`], and handles the
/// response. On transient errors (`Terminated`, `StreamOpen`), triggers a reconnect and retries. A
/// session bound to an earlier connection than the current one is issued again on it
/// ([`ServiceClient::rebind_session`]) and the command sent under it. On ambiguous errors, checks
/// whether a concurrent reconnect already occurred (via the epoch counter) and retries if so,
/// otherwise propagates the error. The wait for the session's issue is boxed, a cold path kept out
/// of every command's future, and `dyn`, as the issue sends its request through this function.
///
/// `HIGH_PRIORITY` is a const generic rather than a runtime parameter to keep it out of
/// the async future state. Because this function contains a retry loop with multiple await
/// points, any runtime parameter would be captured in the compiler-generated future struct
/// for the lifetime of the loop. The `Storage::get` future is heap-allocated via
/// `async_trait` boxing, so every byte in the future state is a per-request allocation
/// cost. Using a const generic resolves the priority value at compile time through
/// monomorphization, adding zero bytes to the future. This is validated by the
/// `test_futures_size` test which enforces a strict upper bound on the get future size.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
pub fn send_with_reconnect<'a, ServiceClientType, const LEN: usize, const HIGH_PRIORITY: bool>(
    service_client: &'a ServiceClientType,
    request_type: ServiceClientType::RequestType,
    session_id: u32,
    chunks: impl Fn() -> [Bytes; LEN] + Send + 'a,
) -> impl Future<Output = Result<Bytes, ServiceClientType::ErrorType>> + Send + 'a
where
    ServiceClientType: ServiceClient,
{
    async move {
        loop {
            let Some(permit) = service_client.acquire_command_permit().await else {
                return Err(service_client
                    .map_send_error(request_type, SendWithReconnectError::PermitAcquire));
            };

            let epoch = service_client.quic().epoch.load(Ordering::Relaxed);
            let stale = match send_command::<HIGH_PRIORITY, true>(
                service_client.quic().clone(),
                request_type.into(),
                service_client.bind_session(request_type, session_id),
                service_client.v4_protocol(),
                &mut chunks(),
            )
            .await
            {
                Ok(payload) => return Ok(payload),
                // error handling for things that cannot be recovered by reconnecting
                // and should be bubbled up to the caller immediately
                Err(err)
                    if matches!(
                        err,
                        QuicClientError::SlowDown
                            | QuicClientError::NotAuthorized
                            | QuicClientError::NotFound
                            | QuicClientError::ClientMessageTooBig
                    ) =>
                {
                    return Err(service_client
                        .map_send_error(request_type, SendWithReconnectError::ClientError(err)));
                }
                Err(QuicClientError::StaleSession) => true,
                // error handling for things that should trigger a reconnect
                Err(QuicClientError::Terminated | QuicClientError::StreamOpen) => false,
                // a non retryable connection error - so just mark as disconnected immediately
                Err(QuicClientError::CrytpoError) => {
                    return Err(service_client
                        .map_send_error(request_type, SendWithReconnectError::Disconnected));
                }
                // error handling for things that have indicated an error, but the error could
                // be related to something else that triggered a reconnect. We should see if we are
                // reconnecting, and if we are then retry the message again otherwise bubble it up
                Err(err) => {
                    drop(permit);

                    let epoch_current = service_client.quic().epoch.load(Ordering::Relaxed);
                    if epoch_current == 0 {
                        return Err(service_client
                            .map_send_error(request_type, SendWithReconnectError::Disconnected));
                    }
                    if epoch >= epoch_current {
                        // Not reconnected, return failure
                        return Err(service_client.map_send_error(
                            request_type,
                            SendWithReconnectError::ClientError(err),
                        ));
                    }

                    // Reconnected, loop and retry
                    continue;
                }
            };
            drop(permit);

            if stale {
                let rebind: Pin<
                    Box<dyn Future<Output = Result<(), ServiceClientType::ErrorType>> + Send + 'a>,
                > = Box::pin(service_client.rebind_session(request_type, session_id));
                rebind.await?;
                continue;
            }

            if Box::pin(reconnect(
                service_client.endpoint_config(),
                service_client.alpn(),
                service_client.auth_adapter().clone(),
                service_client.transport_config(),
                service_client.quic().clone(),
                epoch,
            ))
            .await
            .is_err()
            {
                return Err(service_client
                    .map_send_error(request_type, SendWithReconnectError::ReconnectFailed));
            }
        }
    }
}

fn strip_ipv6_brackets(host: &str) -> &str {
    if host.starts_with('[') && host.ends_with(']') {
        &host[1..host.len() - 1]
    } else {
        host
    }
}

pub mod insecure_client_auth {
    use std::sync::Arc;

    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::ServerName;
    use rustls::pki_types::UnixTime;

    #[derive(Debug)]
    pub struct SkipServerVerification(Arc<rustls::crypto::CryptoProvider>);

    impl SkipServerVerification {
        pub fn new() -> Arc<Self> {
            Arc::new(Self(Arc::new(rustls::crypto::ring::default_provider())))
        }
    }

    impl rustls::client::danger::ServerCertVerifier for SkipServerVerification {
        fn verify_server_cert(
            &self,
            _end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _server_name: &ServerName<'_>,
            _ocsp: &[u8],
            _now: UnixTime,
        ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls12_signature(
                message,
                cert,
                dss,
                &self.0.signature_verification_algorithms,
            )
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls13_signature(
                message,
                cert,
                dss,
                &self.0.signature_verification_algorithms,
            )
        }

        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }
}

fn client_crypto_config(
    alpn: &str,
    certificate_settings: CertificateSettings,
    validate_server_certificate: bool,
) -> Result<rustls::ClientConfig, ProtocolError> {
    let client_builder = if !validate_server_certificate {
        rustls::ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
            .dangerous()
            .with_custom_certificate_verifier(insecure_client_auth::SkipServerVerification::new())
    } else {
        let mut cert_store = client_root_store();
        if let Some(ca_path) = &certificate_settings.custom_ca {
            let ca_certs = load_certs(ca_path).forward_with::<ProtocolError, _>(|| {
                format!("loading CA certificate from {}", ca_path.display())
            })?;
            Arc::make_mut(&mut cert_store).add_parsable_certificates(ca_certs);
        }

        rustls::ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
            .with_root_certificates(cert_store)
    };

    let mut cfg = if let Some(client_certs) = certificate_settings.client {
        // Load client certificate(s)
        let mut certs =
            load_certs(&client_certs.cert_file).forward_with::<ProtocolError, _>(|| {
                format!(
                    "loading client certificate from {}",
                    client_certs.cert_file.display()
                )
            })?;

        // Append chain if provided
        if let Some(chain_path) = &certificate_settings.custom_ca {
            let chain_certs = load_certs(chain_path).forward_with::<ProtocolError, _>(|| {
                format!("loading certificate chain from {}", chain_path.display())
            })?;
            certs.extend(chain_certs);
        }

        // Load private key
        let key =
            load_private_key(&client_certs.pkey_file).forward_with::<ProtocolError, _>(|| {
                format!(
                    "loading private key from {}",
                    client_certs.pkey_file.display()
                )
            })?;

        client_builder
            .with_client_auth_cert(certs, key)
            .internal("building client auth certificate chain")?
    } else {
        client_builder.with_no_client_auth()
    };

    cfg.enable_early_data = true;
    cfg.alpn_protocols = vec![alpn.into()];

    Ok(cfg)
}

#[cfg_attr(debug_assertions, inline(never))]
pub async fn connect(
    config: &EndpointConfig,
    certificate_settings: CertificateSettings,
    alpn: &str,
    transport: TransportConfig,
) -> Result<quinn::Connection, ProtocolError> {
    let remote_url = config.remote_url.as_str();
    let url = Url::parse(remote_url).internal_with(|| format!("remote {remote_url} is invalid"))?;
    let host = url.host_str().unwrap_or_default().to_string();
    let remote_addrs: Vec<_> = (
        strip_ipv6_brackets(host.as_str()),
        url.port().unwrap_or(config.default_port),
    )
        .to_socket_addrs()
        .internal_with(|| format!("remote {remote_url} is invalid"))?
        .collect();
    let remote_addrs = interleave_socket_addrs(remote_addrs);
    let server_name = config.sni_override.as_deref().unwrap_or(host.as_str());

    let validate_certificate = authenticates_server(&url);
    let crypto_config = client_crypto_config(alpn, certificate_settings, validate_certificate)?;

    let mut client_config = quinn::ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(crypto_config).internal("configuring QUIC client crypto")?,
    ));

    let mut transport_config = quinn::TransportConfig::default();
    transport_config
        .max_concurrent_uni_streams(0_u8.into())
        .max_concurrent_bidi_streams(STREAM_COUNT.into());

    transport_config
        .max_idle_timeout(Some(IdleTimeout::from(VarInt::from_u32(IDLE_TIMEOUT_MS))))
        .keep_alive_interval(Some(Duration::from_millis(KEEP_ALIVE_MS)));

    let recv_window = (transport.max_bytes_bandwidth_per_second / 1000) * transport.expected_rtt_ms;
    let send_window = recv_window;
    // Any stream can use at most 3 times the average stream recv window
    let stream_recv_window = (recv_window / STREAM_COUNT as u64) * 3;

    transport_config
        .send_window(send_window)
        .receive_window(VarInt::from_u64(recv_window).map_err(|_err| {
            lore_warn!("recv_window {recv_window} exceeds VarInt max");
            ProtocolError::internal("client initialization failure")
        })?)
        .stream_receive_window(VarInt::from_u64(stream_recv_window).map_err(|_err| {
            lore_warn!("stream_recv_window {stream_recv_window} exceeds VarInt max");
            ProtocolError::internal("client initialization failure")
        })?)
        .datagram_receive_buffer_size(None)
        .datagram_send_buffer_size(0);

    let mut ack_freq_config = AckFrequencyConfig::default();
    ack_freq_config.reordering_threshold(VarInt::from_u32(PACKET_THRESHOLD - 1));

    transport_config
        .send_fairness(false)
        .packet_threshold(PACKET_THRESHOLD)
        .time_threshold(TIME_THRESHOLD)
        .max_rtt(Duration::from_millis(MAX_RTT_MS))
        .ack_frequency_config(Some(ack_freq_config));
    #[cfg(not(feature = "test-util"))]
    transport_config.accept_marked_stream_frames();
    #[cfg(feature = "test-util")]
    if !connects_without_marked_stream_frames(remote_url) {
        transport_config.accept_marked_stream_frames();
    }

    transport_config.congestion_controller_factory(
        transport
            .congestion_algorithm
            .controller_factory(transport.initial_cwnd, send_window),
    );

    lore_trace!("QUIC transport config: {transport_config:?}");

    client_config.transport_config(Arc::new(transport_config));

    let connection = connect_happy_eyeballs(
        remote_addrs,
        Duration::from_millis(HAPPY_EYEBALLS_DELAY_MS),
        |remote_addr| {
            connect_to_addr(
                client_config.clone(),
                host.clone(),
                remote_addr,
                server_name.to_string(),
            )
        },
    )
    .await;
    if let Some(connection) = connection {
        return Ok(connection);
    }

    // Every candidate address failed; the server is unreachable. Classify as
    // `Disconnected`. Per-attempt details are logged above.
    lore_debug!("QUIC connect failed {remote_url}");
    Err(ProtocolError::from(Disconnected))
}

#[lore_macro::test_pub]
fn interleave_socket_addrs(remote_addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let Some(first) = remote_addrs.first() else {
        return remote_addrs;
    };
    let prefer_ipv6 = first.is_ipv6();
    let (preferred, fallback): (Vec<_>, Vec<_>) = remote_addrs
        .into_iter()
        .partition(|addr| addr.is_ipv6() == prefer_ipv6);
    let mut preferred = preferred.into_iter();
    let mut fallback = fallback.into_iter();
    let mut interleaved = Vec::with_capacity(preferred.len() + fallback.len());

    loop {
        if let Some(addr) = preferred.next() {
            interleaved.push(addr);
        } else {
            interleaved.extend(fallback);
            break;
        }
        if let Some(addr) = fallback.next() {
            interleaved.push(addr);
        } else {
            interleaved.extend(preferred);
            break;
        }
    }

    interleaved
}

#[lore_macro::test_pub]
async fn connect_happy_eyeballs<T, F, Fut>(
    remote_addrs: Vec<SocketAddr>,
    attempt_delay: Duration,
    mut connect: F,
) -> Option<T>
where
    F: FnMut(SocketAddr) -> Fut,
    Fut: Future<Output = Option<T>>,
{
    let mut remote_addrs = remote_addrs.into_iter();
    let mut attempts = FuturesUnordered::new();
    attempts.push(connect(remote_addrs.next()?));

    let mut next_addr = remote_addrs.next();
    let delay = tokio::time::sleep(attempt_delay);
    tokio::pin!(delay);

    loop {
        if next_addr.is_none() {
            while let Some(result) = attempts.next().await {
                if result.is_some() {
                    return result;
                }
            }
            return None;
        }

        tokio::select! {
            result = attempts.next(), if !attempts.is_empty() => {
                if let Some(Some(connection)) = result {
                    // Dropping `attempts` cancels the losing Quinn handshakes because each
                    // production future owns its `Connecting` and `Endpoint`.
                    return Some(connection);
                }
                if attempts.is_empty() {
                    let Some(addr) = next_addr.take() else {
                        continue;
                    };
                    attempts.push(connect(addr));
                    next_addr = remote_addrs.next();
                    delay.as_mut().reset(tokio::time::Instant::now() + attempt_delay);
                }
            }
            _ = &mut delay, if attempts.len() < HAPPY_EYEBALLS_MAX_IN_FLIGHT => {
                let Some(addr) = next_addr.take() else {
                    continue;
                };
                attempts.push(connect(addr));
                next_addr = remote_addrs.next();
                delay.as_mut().reset(tokio::time::Instant::now() + attempt_delay);
            }
        }
    }
}

/// Raises `socket`'s receive buffer to `bytes` when it is smaller, and leaves a buffer of at least
/// that size alone. The OS may grant less than asked: Linux caps the request at
/// `net.core.rmem_max`, and allocates and reports twice what it grants.
pub fn raise_receive_buffer(socket: &std::net::UdpSocket, bytes: usize) {
    let socket = socket2::SockRef::from(socket);
    if socket.recv_buffer_size().is_ok_and(|size| size >= bytes) {
        return;
    }
    let result = socket.set_recv_buffer_size(bytes);
    lore_debug!(
        "QUIC socket receive buffer {:?} after asking for {bytes} bytes: {result:?}",
        socket.recv_buffer_size()
    );
}

async fn connect_to_addr(
    client_config: quinn::ClientConfig,
    host: String,
    remote_addr: SocketAddr,
    server_name: String,
) -> Option<quinn::Connection> {
    lore_debug!("QUIC connecting to {host} at {remote_addr}");
    let bind = if remote_addr.is_ipv6() {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
    } else {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
    };
    // The guard is what registers the UDP socket with net's reactor —
    // `tokio::net::UdpSocket::from_std` binds to whichever is current — and is scoped to the
    // synchronous construction, never held across an await. `NetRuntime` covers the drivers
    // quinn spawns later, here and on reconnect, but not this.
    //
    // This is `Endpoint::client` with the runtime supplied. Its dual-stack call is not
    // reproduced because the bind family is derived from the remote address above, so an
    // IPv6 socket is only ever used to reach an IPv6 peer.
    let endpoint = {
        let _guard = lore_base::runtime::net_runtime().enter();
        std::net::UdpSocket::bind(bind).and_then(|socket| {
            raise_receive_buffer(&socket, RECEIVE_BUFFER_BYTES);
            quinn::Endpoint::new(
                quinn::EndpointConfig::default(),
                None,
                socket,
                Arc::new(crate::quic::net_runtime::NetRuntime),
            )
        })
    };
    let mut endpoint = match endpoint {
        Ok(endpoint) => endpoint,
        Err(err) => {
            lore_debug!("QUIC failed binding socket to {bind} for {remote_addr}: {err}");
            return None;
        }
    };
    endpoint.set_default_client_config(client_config);

    // `connect` resolves timers and any lazily created state against the current runtime, so
    // enter net here too rather than relying on the caller's — this is also the reconnect path.
    let connect_result = {
        let _guard = lore_base::runtime::net_runtime().enter();
        endpoint.connect(remote_addr, server_name.as_str())
    };
    let connecting = match connect_result {
        Ok(connecting) => connecting,
        Err(err) => {
            lore_debug!("Failed QUIC connect to {remote_addr}: {err}");
            return None;
        }
    };
    match tokio::time::timeout(Duration::from_secs(HANDSHAKE_TIMEOUT_SECS), connecting).await {
        Ok(Ok(connection)) => {
            lore_debug!("Success QUIC connecting to {remote_addr}");
            Some(connection)
        }
        Ok(Err(err)) => {
            lore_debug!("Failed QUIC connecting to {remote_addr}: {err}");
            None
        }
        Err(_) => {
            lore_debug!("QUIC handshake timeout to {remote_addr}");
            None
        }
    }
}

/// Replaces the connection of `epoch` with a new one to the same server, authorized again through
/// `auth_adapter`, unless another caller replaced it already.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
pub fn reconnect<AuthErrorType>(
    config: EndpointConfig,
    alpn: &str,
    auth_adapter: Arc<dyn AuthAdapter<ErrorType = AuthErrorType>>,
    transport_config: TransportConfig,
    connection: Arc<QuicConnection>,
    epoch: u32,
) -> impl Future<Output = Result<(), ReconnectError>>
where
    AuthErrorType: std::error::Error + Send + Sync,
{
    async move {
        bodies::reconnect(
            &config,
            alpn,
            &|| auth_adapter.client_certs(),
            &|connection| auth_adapter.reconnect_authorize(connection),
            &transport_config,
            &connection,
            epoch,
        )
        .await
    }
}

/// Open an additional stream on the connection and return the index to send on.
///
/// `stream_count` is published as the number of open streams, so that `send_command`,
/// which compares its round-robin index against it, stops asking for more streams once
/// all `STREAM_COUNT` of them exist.
async fn add_stream(connection: Arc<QuicConnection>) -> Result<u32, QuicClientError> {
    let mut connection_lock = connection.connection.write().await;

    let stream_index = connection_lock.writer.len() as u32;

    if stream_index < STREAM_COUNT {
        let (send, recv) = connection_lock
            .connection
            .open_bi()
            .await
            .inspect_err(|err| {
                if stream_index == 0 {
                    lore_debug!("Unable to open base stream: {err}");
                }
            })
            .map_err(|_err| QuicClientError::StreamOpen)?;
        connection_lock.push_stream(send, recv, &connection);

        connection
            .stream_count
            .store(stream_index + 1, Ordering::Relaxed);

        Ok(stream_index)
    } else {
        Ok(stream_index - 1)
    }
}

/// Counts a request as outstanding on a stream for as long as the guard is alive.
///
/// The count is what [`select_stream`] balances on, so it has
/// to come back down on every way out of a send - error returns and a dropped send future
/// included, not just the successful path.
#[lore_macro::test_pub]
struct StreamInflightGuard<'a> {
    inflight: &'a AtomicU64,
}

impl<'a> StreamInflightGuard<'a> {
    #[lore_macro::test_pub]
    fn new(inflight: &'a AtomicU64) -> Self {
        inflight.fetch_add(1, Ordering::Relaxed);
        Self { inflight }
    }
}

impl Drop for StreamInflightGuard<'_> {
    fn drop(&mut self) {
        self.inflight.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Select the stream to send a command on: of the streams that command may use, the one with
/// the fewest requests outstanding.
///
/// A high priority command may use any stream. Everything else is confined to
/// `PRIORITY_STREAM_COUNT..reader_count`, so bulk traffic can never crowd the metadata path off
/// the streams kept for it. Until that many streams exist there is nothing to reserve yet, and
/// every command shares whatever is open.
///
/// Balancing on outstanding requests rather than round-robining matters because a QUIC stream is
/// an in-order byte FIFO: a stream still draining a large response would keep receiving its turn
/// under round-robin, queueing new requests behind bytes already in flight. It also keeps the
/// client honest about the server's per-stream processing limit, which it would otherwise walk
/// into on one stream while others sat idle.
///
/// Ties resolve to the lowest eligible index, which deliberately keeps a caller that issues one
/// request at a time on a single stream rather than scattering requests that were never
/// concurrent.
#[lore_macro::test_pub]
fn select_stream(stream_inflight: &[AtomicU64], reader_count: u32, high_priority: bool) -> u32 {
    let first = if high_priority || reader_count <= PRIORITY_STREAM_COUNT {
        0
    } else {
        PRIORITY_STREAM_COUNT
    };

    let mut min_inflight = u64::MAX;
    let mut min_stream = first;
    for i in first..reader_count {
        let inflight = stream_inflight[i as usize].load(Ordering::Relaxed);
        if inflight < min_inflight {
            min_inflight = inflight;
            min_stream = i;
        }
    }
    min_stream
}

pub fn send_normal(
    connection: Arc<QuicConnection>,
    command: QuicOpCode,
    session: BoundSession,
    v4: bool,
    chunks: &mut [Bytes],
) -> impl Future<Output = Result<Bytes, QuicClientError>> + '_ {
    send_command::<false, true>(connection, command, session, v4, chunks)
}

/// Announces the client's user agent for a connection, sent once on connect and again on each
/// reconnect. Both QUIC protocols carry this same message under their own opcode, and both handle
/// it at the connection layer rather than in a service.
///
/// Request:  user agent, ASCII, at most 256 bytes
/// Response: empty
///
/// Advisory only: the server discards an empty, oversized or non-ASCII value rather than rejecting
/// it, so a client that cannot identify itself still gets a working connection.
///
/// Returns once the bytes are written rather than once the server has acknowledged them, so
/// establishing a connection costs no round trip for it. Being written first on the initial stream
/// still puts it ahead of every command later written to that stream; a command that opens a
/// second stream can be handled first, and is then recorded with no user agent.
pub async fn send_client_identify(
    connection: Arc<QuicConnection>,
    command: QuicOpCode,
    v4: bool,
    user_agent: &str,
) -> Result<(), QuicClientError> {
    send_without_response(
        connection,
        command,
        0,
        v4,
        &mut [
            Bytes::default(),
            Bytes::copy_from_slice(user_agent.as_bytes()),
        ],
    )
    .await
}

pub fn send_high_priority(
    connection: Arc<QuicConnection>,
    command: QuicOpCode,
    session: BoundSession,
    v4: bool,
    chunks: &mut [Bytes],
) -> impl Future<Output = Result<Bytes, QuicClientError>> + '_ {
    send_command::<true, true>(connection, command, session, v4, chunks)
}

pub fn send_normal_with_reconnect<'a, ServiceClientType, const LEN: usize>(
    service_client: &'a ServiceClientType,
    request_type: ServiceClientType::RequestType,
    session_id: u32,
    chunks: impl Fn() -> [Bytes; LEN] + Send + 'a,
) -> impl Future<Output = Result<Bytes, ServiceClientType::ErrorType>> + Send + 'a
where
    ServiceClientType: ServiceClient,
{
    send_with_reconnect::<ServiceClientType, LEN, false>(
        service_client,
        request_type,
        session_id,
        chunks,
    )
}

pub fn send_high_priority_with_reconnect<'a, ServiceClientType, const LEN: usize>(
    service_client: &'a ServiceClientType,
    request_type: ServiceClientType::RequestType,
    session_id: u32,
    chunks: impl Fn() -> [Bytes; LEN] + Send + 'a,
) -> impl Future<Output = Result<Bytes, ServiceClientType::ErrorType>> + Send + 'a
where
    ServiceClientType: ServiceClient,
{
    send_with_reconnect::<ServiceClientType, LEN, true>(
        service_client,
        request_type,
        session_id,
        chunks,
    )
}

/// The frames a stream's queue keeps room for once it empties after a burst.
#[lore_macro::test_pub]
const QUEUE_FRAMES_KEPT: usize = 64;

const _: () = assert!(STREAM_COUNT <= u8::MAX as u32 + 1);

/// A command's frame on its way to its stream's writer ([`write_stream`]), with the channel that
/// completes the command.
#[lore_macro::test_pub]
struct QueuedFrame {
    chunks: FrameChunks,
    command_id: u32,
    reply: PendingResultSender,
    /// Whether the command waits for its answer, rather than only for its frame to be written.
    await_response: bool,
    /// When the frame was queued, set only while the stream's responses are observed.
    queued: Option<Instant>,
}

impl QueuedFrame {
    /// The frame of `header` and then `body` of the command `command_id`, taking the chunks of
    /// `body`, queued at `queued`.
    #[lore_macro::test_pub]
    fn new(
        header: Bytes,
        body: &mut [Bytes],
        command_id: u32,
        reply: PendingResultSender,
        await_response: bool,
        queued: Option<Instant>,
    ) -> Self {
        Self {
            chunks: FrameChunks::new(header, body),
            command_id,
            reply,
            await_response,
            queued,
        }
    }
}

/// What the task that writes a stream ([`write_stream`]) shares with the commands it writes for:
/// the frames it has taken from its channel, and the commands waiting for their answer on the
/// stream.
struct StreamShared {
    queue: parking_lot::Mutex<StreamQueue>,
    pending: Arc<PendingCommands>,
}

/// The frames a stream's writer has taken from its channel and not yet written in full. The writer
/// holds the lock while it takes frames and while it writes, never across an await, so a command
/// that takes its frame back under the lock ([`StreamQueue::take_back`]) finds it either not yet
/// taken, or queued and not being written.
#[lore_macro::test_pub]
struct StreamQueue {
    frames: FrameQueue<FrameEntry>,
    /// When the stream is reset if the first frame, whose command was dropped part way through its
    /// write, is not yet written in full.
    finish_by: Option<tokio::time::Instant>,
    /// The writer's waker, while it waits.
    waker: Option<Waker>,
    /// Whether the writer takes no frame from its channel ([`QuicConnection::hold_writers`]).
    #[cfg(feature = "test-util")]
    held: bool,
}

/// The command of a frame in a [`StreamQueue`].
#[lore_macro::test_pub]
struct FrameEntry {
    command_id: u32,
    /// Completes a command that does not wait for its answer once its frame is written.
    written: Option<PendingResultSender>,
    /// Whether the frame's command was dropped part way through its write. The rest of the frame
    /// counts as a request outstanding on the stream, which [`select_stream`] balances on, until
    /// it is written or fails.
    dropped: bool,
}

impl Default for StreamQueue {
    fn default() -> Self {
        Self {
            frames: FrameQueue::new(QUEUE_FRAMES_KEPT),
            finish_by: None,
            waker: None,
            #[cfg(feature = "test-util")]
            held: false,
        }
    }
}

impl StreamQueue {
    /// Puts `frame` at the end of the queue, and its command among those waiting for an answer on
    /// the stream, unless the command is gone, the stream's reader has stopped, or the stream
    /// failed with `failed`. A command that waits only for its frame to be written waits among
    /// them on a channel nothing reads, so that its answer is taken and discarded.
    #[lore_macro::test_pub]
    fn push(
        &mut self,
        frame: QueuedFrame,
        pending: &PendingCommands,
        failed: Option<&QuicClientError>,
    ) {
        let QueuedFrame {
            chunks,
            command_id,
            reply,
            await_response,
            queued,
        } = frame;
        if reply.is_closed() {
            return;
        }
        if let Some(error) = failed {
            let _ = reply.send(Err(error.clone()));
            return;
        }
        let written = if await_response {
            if !pending.wait_for(command_id, reply, queued) {
                return;
            }
            None
        } else {
            if !pending.wait_for(command_id, oneshot::channel().0, queued) {
                let _ = reply.send(Err(QuicClientError::Terminated));
                return;
            }
            Some(reply)
        };
        self.frames.push(
            chunks,
            FrameEntry {
                command_id,
                written,
                dropped: false,
            },
        );
    }

    /// Takes out the frames at the front written in full, recording each as written among the
    /// commands `pending` holds, completing each command that waits only for that, and taking the
    /// rest of a dropped frame off `inflight`, the stream's count of requests outstanding.
    #[lore_macro::test_pub]
    fn pop_written(&mut self, pending: &PendingCommands, inflight: &AtomicU64) {
        let finish_by = &mut self.finish_by;
        self.frames.pop_written(|frame| {
            pending.written(frame.command_id);
            if let Some(written) = frame.written {
                let _ = written.send(Ok(Bytes::new()));
            }
            if frame.dropped {
                inflight.fetch_sub(1, Ordering::Relaxed);
                *finish_by = None;
            }
        });
    }

    /// Fails every frame queued with `error`, as no answer will come for a frame the stream did not
    /// take in full, taking the rest of a dropped frame off `inflight`.
    fn fail(&mut self, error: &QuicClientError, pending: &PendingCommands, inflight: &AtomicU64) {
        self.frames.fail(|frame| {
            pending.fail(frame.command_id, error.clone());
            if let Some(written) = frame.written {
                let _ = written.send(Err(error.clone()));
            }
            if frame.dropped {
                inflight.fetch_sub(1, Ordering::Relaxed);
            }
        });
        self.finish_by = None;
    }

    /// Takes back the frame of the command `command_id`, whose chunks may be memory its caller
    /// lends only until the command is done, when the command ends without its frame known to be
    /// written. A frame none of which is written is taken out, with the command's place among
    /// those waiting for an answer, as none will come. A frame written in part is finished from a
    /// copy of its rest ([`FrameQueue::take_back`]). The rest counts as a request outstanding on
    /// `inflight`, the stream's count, until it is written, and is given until
    /// [`FINISH_FRAME_TIMEOUT`] from now before the stream is reset. A frame not in the queue, not
    /// yet taken from the channel or written in full, is left alone.
    #[lore_macro::test_pub]
    fn take_back(&mut self, command_id: u32, pending: &PendingCommands, inflight: &AtomicU64) {
        match self
            .frames
            .take_back(|frame| frame.command_id == command_id)
        {
            TakenBack::Absent => {}
            TakenBack::Removed(_) => pending.remove(command_id),
            TakenBack::Started(frame) => {
                frame.dropped = true;
                inflight.fetch_add(1, Ordering::Relaxed);
                self.finish_by = Some(tokio::time::Instant::now() + finish_frame_timeout());
                self.wake();
            }
        }
    }

    /// Keeps the waker of `cx`, the writer's, to wake it when the queue changes other than through
    /// its channel.
    fn wait(&mut self, cx: &Context<'_>) {
        if !self
            .waker
            .as_ref()
            .is_some_and(|waker| waker.will_wake(cx.waker()))
        {
            self.waker = Some(cx.waker().clone());
        }
    }

    fn wake(&mut self) {
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }
}

/// A command whose frame is queued for its stream's writer, and the channel its result comes on.
/// Dropped before its result, as when the command's future is dropped, or after one that does not
/// show its frame written, it takes its frame back ([`StreamQueue::take_back`]), so nothing reads
/// the command's chunks after it.
struct QueuedCommand<'a> {
    result: oneshot::Receiver<Result<Bytes, QuicClientError>>,
    stream: Arc<StreamShared>,
    command_id: u32,
    /// Whether the frame is known to be written in full.
    written: bool,
    inflight: StreamInflightGuard<'a>,
}

impl Drop for QueuedCommand<'_> {
    fn drop(&mut self) {
        if self.written {
            return;
        }
        self.result.close();
        self.stream.queue.lock().take_back(
            self.command_id,
            &self.stream.pending,
            self.inflight.inflight,
        );
    }
}

/// Writes the frames queued on `frames` to `send`, the send half of the stream at `stream_index`,
/// in the order they are queued, each whole, and every frame queued at once in as few writes as
/// the stream's flow control allows, and one more where the queue's buffer wraps
/// ([`FrameQueue::unwritten`]). Runs as a task of its own on the net runtime, without the
/// context of the command that opens the stream, as it serves every command the stream carries,
/// until the channel is closed and every frame queued is written or failed.
///
/// The writer takes every frame from the channel as it comes, so that a command ended before its
/// frame is written takes it back from the queue ([`StreamQueue::take_back`]), and registers the
/// frame's command with the stream's [`ResponseReader`] as it takes the frame, before any of it is
/// written. A frame whose command is gone by then is dropped unwritten.
///
/// A write that fails fails every frame queued, and every frame after it, with the write's error
/// ([`frame_write_error`]). The rest of a frame whose command was dropped part way through its
/// write that is not written within [`FINISH_FRAME_TIMEOUT`] has the stream reset, and fails
/// every frame queued as a write to a reset stream does, with `Terminated`.
async fn write_stream(
    mut send: quinn::SendStream,
    mut frames: mpsc::UnboundedReceiver<QueuedFrame>,
    stream: Arc<StreamShared>,
    stream_inflight: Arc<[AtomicU64; STREAM_COUNT as usize]>,
    stream_index: u8,
) {
    let inflight = &stream_inflight[stream_index as usize];
    let mut failed = None;
    let mut finish: Option<Pin<Box<tokio::time::Sleep>>> = None;
    std::future::poll_fn(|cx| {
        let mut queue = stream.queue.lock();
        #[cfg(feature = "test-util")]
        if queue.held {
            queue.wait(cx);
            return Poll::Pending;
        }
        let closed = loop {
            match frames.poll_recv(cx) {
                Poll::Ready(Some(frame)) => queue.push(frame, &stream.pending, failed.as_ref()),
                Poll::Ready(None) => break true,
                Poll::Pending => break false,
            }
        };
        while failed.is_none() && !queue.frames.is_empty() {
            let (chunks, message_starts) = queue.frames.unwritten();
            let written =
                std::pin::pin!(send.write_message_chunks(chunks, message_starts)).poll(cx);
            match written {
                Poll::Ready(Ok(_)) => queue.pop_written(&stream.pending, inflight),
                Poll::Ready(Err(err)) => {
                    let error = frame_write_error(err);
                    queue.fail(&error, &stream.pending, inflight);
                    failed = Some(error);
                }
                Poll::Pending => break,
            }
        }
        if finish_overdue(&mut finish, queue.finish_by, cx) {
            lore_warn!(
                "QUIC stream {} reset: the rest of a dropped frame was not written within {:?}",
                send.id(),
                finish_frame_timeout()
            );
            let _ = send.reset(VarInt::from_u32(0));
            let error = QuicClientError::Terminated;
            queue.fail(&error, &stream.pending, inflight);
            failed = Some(error);
        }
        if closed && queue.frames.is_empty() {
            return Poll::Ready(());
        }
        queue.wait(cx);
        Poll::Pending
    })
    .await;
}

/// Whether `deadline`, by which the rest of a dropped frame must be written, has passed, polling
/// `finish`, the sleep until it, with `cx`, and dropping the sleep once there is no deadline. The
/// sleep is boxed, as a frame is dropped part way through its write only on a cold path.
fn finish_overdue(
    finish: &mut Option<Pin<Box<tokio::time::Sleep>>>,
    deadline: Option<tokio::time::Instant>,
    cx: &mut Context<'_>,
) -> bool {
    let Some(deadline) = deadline else {
        *finish = None;
        return false;
    };
    let finish = finish.get_or_insert_with(|| Box::pin(tokio::time::sleep_until(deadline)));
    if finish.deadline() != deadline {
        finish.as_mut().reset(deadline);
    }
    finish.as_mut().poll(cx).is_ready()
}

/// A failed frame write as a client error. A stream reset or stopped by the server takes no further
/// frame, so a write to one fails as a lost connection does.
fn frame_write_error(err: quinn::WriteError) -> QuicClientError {
    match err {
        quinn::WriteError::ConnectionLost(_) | quinn::WriteError::ClosedStream => {
            QuicClientError::Terminated
        }
        quinn::WriteError::Stopped(_) => {
            lore_warn!("QUIC write: {err}");
            QuicClientError::Terminated
        }
        err @ quinn::WriteError::ZeroRttRejected => {
            lore_warn!("{}: {err}", QuicClientError::WriteChunks);
            QuicClientError::WriteChunks
        }
    }
}

/// Send a command, waiting for its response only when `AWAIT_RESPONSE`.
///
/// `AWAIT_RESPONSE` is a const parameter rather than a split into a write half and a wait half so
/// that each instantiation is a single future: a wait half awaited by a write half would nest one
/// future inside the other and grow the send path. A `false` instantiation resolves as soon as the
/// frame is written, yielding `Bytes::default()`.
///
/// The command takes the chunks of `chunks` after its first, the header's slot, which it leaves
/// alone, as the body of its frame, and queues the frame for the stream's writer
/// ([`write_stream`]), which writes it on the net runtime, after the frames queued before it, and
/// completes the command. Queuing the frame takes no lock the stream's writer holds. The command
/// takes that lock only when it ends without its frame known to be written ([`QueuedCommand`]).
///
/// A command on a stream whose reader has stopped, that the peer has stopped reading, or that a
/// dropped frame's finish reset, fails with `Terminated`, as one on a lost connection does, so
/// `send_with_reconnect` reconnects.
///
/// A command whose session is bound to another connection than the one held is not written, and
/// answers `StaleSession` ([`BoundSession`]).
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
pub fn send_command<const HIGH_PRIORITY: bool, const AWAIT_RESPONSE: bool>(
    connection: Arc<QuicConnection>,
    command: QuicOpCode,
    session: BoundSession,
    v4: bool,
    chunks: &mut [Bytes],
) -> impl Future<Output = Result<Bytes, QuicClientError>> + '_ {
    async move {
        {
            let stream_index = connection.counter.fetch_add(1, Ordering::Relaxed) % STREAM_COUNT;
            let stream_count = connection.stream_count.load(Ordering::Relaxed);

            if stream_count != 0 && stream_index >= stream_count {
                // Box the rare path to avoid increasing send_command future size
                Box::pin(add_stream(connection.clone())).await?;
            }
        }

        connection.last_send.store(
            connection.created.elapsed().as_millis() as u64,
            Ordering::Relaxed,
        );

        let mut queued = {
            let connection_lock = connection.connection.read().await;
            if connection_lock.reader.is_empty() {
                lore_debug!("No quic stream available when sending command");
                return Err(QuicClientError::StreamOpen);
            }
            if session.generation != ANY_GENERATION && session.generation != connection.generation()
            {
                return Err(QuicClientError::StaleSession);
            }

            // Select stream based on priority, computed inside lock to avoid living across await
            // points
            let reader_count = connection_lock.reader.len() as u32;
            let stream_index = select_stream(
                connection.stream_inflight.as_slice(),
                reader_count,
                HIGH_PRIORITY,
            ) as usize
                % connection_lock.reader.len();
            let inflight = StreamInflightGuard::new(&connection.stream_inflight[stream_index]);

            // The first chunk is the header's slot, filled in only in the queued frame.
            let total_size: usize = chunks.iter().skip(1).map(|buffer| buffer.len()).sum();
            if total_size > connection.max_chunk_size {
                lore_debug!(
                    "Client '{command}' message too big - message size '{total_size}' exceeds {}",
                    connection.max_chunk_size
                );
                return Err(QuicClientError::ClientMessageTooBig);
            }

            let writer = &connection_lock.writer[stream_index];
            let command_id = writer.stream.pending.next_id();
            let header = if v4 {
                let header =
                    CommandHeader::new_with_session(command, command_id, total_size, session.id);
                Bytes::from_owner(header.to_bytes_v4())
            } else {
                Bytes::from_owner(CommandHeader::new(command, command_id, total_size).to_bytes())
            };
            let (reply, result) = oneshot::channel();
            let queued = writer.stream.pending.observed().then(Instant::now);
            if writer
                .frames
                .send(QueuedFrame::new(
                    header,
                    chunks.get_mut(1..).unwrap_or_default(),
                    command_id,
                    reply,
                    AWAIT_RESPONSE,
                    queued,
                ))
                .is_err()
            {
                return Err(QuicClientError::Terminated);
            }
            QueuedCommand {
                result,
                stream: writer.stream.clone(),
                command_id,
                written: false,
                inflight,
            }
        };

        let result = match (&mut queued.result).await {
            Ok(result) => result,
            Err(err) => {
                lore_warn!("{}: {err}", QuicClientError::Read);
                Err(QuicClientError::Read)
            }
        };
        queued.written = shows_frame_written(&result);
        result
    }
}

/// Send a command and return once its bytes are written, discarding the response.
///
/// Completes without a network round trip: the write lands in the connection's send buffer,
/// which for a small message on a healthy connection has credit to spare. Only for commands whose
/// response carries nothing a caller can act on - a failure after the write is invisible here.
pub async fn send_without_response(
    connection: Arc<QuicConnection>,
    command: QuicOpCode,
    session_id: u32,
    v4: bool,
    chunks: &mut [Bytes],
) -> Result<(), QuicClientError> {
    send_command::<false, false>(
        connection,
        command,
        BoundSession::any(session_id),
        v4,
        chunks,
    )
    .await
    .map(|_| ())
}

mod bodies {
    use super::*;

    /// The body of [`reconnect`], which asks `client_certs` for the certificates of each attempt
    /// and `reconnect_authorize` for the authorization of the connection it makes.
    #[cfg_attr(debug_assertions, inline(never))]
    pub async fn reconnect<'a>(
        config: &EndpointConfig,
        alpn: &str,
        client_certs: &(dyn Fn() -> CertificateSettings + Send + Sync),
        reconnect_authorize: &'a (
                dyn Fn(Arc<QuicConnection>) -> BoxFuture<'a, Result<(), QuicClientError>>
                    + Send
                    + Sync
            ),
        transport_config: &TransportConfig,
        connection: &Arc<QuicConnection>,
        epoch: u32,
    ) -> Result<(), ReconnectError> {
        let remote_url = &config.remote_url;
        let Ok(_permit) = connection.reconnect_guard.acquire().await else {
            return Err(ReconnectError::from(Disconnected));
        };

        let epoch_current = connection.epoch.load(Ordering::Relaxed);
        if epoch_current == 0 {
            // Reconnection failed, give up
            return Err(ReconnectError::from(Disconnected));
        }
        if epoch < epoch_current {
            // Something else reconnected
            return Ok(());
        }

        let elapsed = connection.created.elapsed().as_millis() as u64;
        {
            let quinn = connection.connection.read().await;
            let connection_id = quinn.connection.stable_id();
            lore_warn!(
                "QUIC lost connection {connection_id} to {remote_url} after {:.2}s: {:?} (last send: {:.2}s, last recv: {:.2}s)",
                elapsed as f64 / 1000.0,
                quinn.connection.close_reason(),
                elapsed.saturating_sub(connection.last_send.load(Ordering::Relaxed)) as f64
                    / 1000.0,
                elapsed.saturating_sub(connection.last_recv.load(Ordering::Relaxed)) as f64
                    / 1000.0
            );

            lore_debug!(
                "QUIC connection {connection_id} stats: {:?}",
                quinn.connection.stats()
            );

            quinn.connection.close(0u32.into(), b"lost connection");
        }

        if let Some(max_reconnects) = connection.max_reconnects
            // will be 1 for the initial successful initial connect, therefore if greater
            // than the max is when we have reached the limit
            && epoch_current > max_reconnects
        {
            lore_info!("Total reconnects to {remote_url} exhausted - not reconnecting");
            // Indicate that any pending commands entering their retry flow should give up
            connection.epoch.store(0, Ordering::Relaxed);
            return Err(ReconnectError::from(Disconnected));
        }

        let mut retry_count = 1;
        let mut retry = crate::util::retry(
            RECONNECT_START_DELAY,
            RECONNECT_MAX_DELAY,
            RECONNECT_MAX_ATTEMPTS,
        );

        loop {
            lore_info!(
                "Reconnecting to {} attempt {retry_count} / {RECONNECT_MAX_ATTEMPTS}",
                remote_url
            );

            let start = Instant::now();

            match connect(config, client_certs(), alpn, transport_config.clone()).await {
                Ok(quic_connection) => {
                    lore_debug!(
                        "QUIC reconnected to {remote_url} in {}ms",
                        start.elapsed().as_millis()
                    );

                    let connection_id = quic_connection.stable_id();

                    {
                        let mut held = connection.connection.write().await;
                        for reader in held.reader.drain(..) {
                            let _ = reader.task.await;
                        }

                        held.reader = vec![];
                        held.writer = vec![];
                        held.connection = quic_connection;
                        connection.generation.fetch_add(1, Ordering::Relaxed);
                    }

                    let restart_flow = connection
                        .create_initial_stream()
                        .and_then(|_| reconnect_authorize(connection.clone()));
                    match restart_flow.await {
                        Ok(_) => {
                            connection.stream_count.store(1, Ordering::Relaxed);
                            // Indicate that the reconnect attempt was successful and let any
                            // pending commands see that they can just early out and resend
                            let epoch_current =
                                1 + connection.epoch.fetch_add(1, Ordering::Relaxed);

                            lore_debug!(
                                "QUIC reconnection {connection_id} to {remote_url} complete in {}ms ({epoch} -> {epoch_current})",
                                start.elapsed().as_millis()
                            );

                            break;
                        }
                        Err(
                            QuicClientError::StreamOpen
                            | QuicClientError::Terminated
                            | QuicClientError::SlowDown,
                        ) => {
                            lore_debug!("Reconnect authorization failed, retry");
                            if !retry.wait().await {
                                lore_debug!("Reconnect attempts exhausted, giving up");
                                {
                                    let connection = connection.connection.write().await;
                                    connection.connection.close(0u32.into(), b"failed connect");
                                }
                                // Indicate that any pending commands entering this flow should give up
                                connection.epoch.store(0, Ordering::Relaxed);
                                return Err(ReconnectError::from(Disconnected));
                            }
                        }
                        Err(err) => {
                            {
                                let connection = connection.connection.read().await;
                                connection
                                    .connection
                                    .close(0u32.into(), b"failed authorization");
                            }
                            // Indicate that any pending commands entering this flow should give up
                            connection.epoch.store(0, Ordering::Relaxed);

                            lore_error!("Failed to reconnect, authorization failed: {err}");
                            return Err(ReconnectError::from(NotAuthorized));
                        }
                    }
                }
                Err(err) => {
                    lore_debug!("Reconnect attempt failed: {err}");
                    if !retry.wait().await {
                        lore_debug!("Reconnect attempts exhausted, giving up");
                        {
                            let connection = connection.connection.write().await;
                            connection.connection.close(0u32.into(), b"failed connect");
                        }
                        // Indicate that any pending commands entering this flow should give up
                        connection.epoch.store(0, Ordering::Relaxed);
                        return Err(ReconnectError::from(Disconnected));
                    }
                }
            }

            retry_count += 1;
        }

        lore_info!("Reconnected to {}", remote_url);

        Ok(())
    }
}
