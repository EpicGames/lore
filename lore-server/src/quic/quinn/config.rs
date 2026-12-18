// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::fmt;
use std::fmt::Formatter;
use std::net::SocketAddr;
use std::num::NonZeroU8;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use lore_transport::quic::client::CongestionAlgorithm;
use lore_transport::quic::client::STREAM_COUNT;
use lore_transport::tls;
use quinn::VarInt;
use rustls::server::NoClientAuth;
use rustls::server::danger::ClientCertVerifier;
use tracing::info;

use crate::quic::StreamHandlerFactory;
use crate::quic::initial_cwnd::InitialCwndBytes;

#[lore_macro::test_pub]
pub struct QuinnConfig {
    // In observability, what is the label that distinguishes this Quinn
    // server from others?
    pub(crate) server_metrics_name: String,
    pub(crate) address: SocketAddr,
    /// A UDP socket the caller bound itself, served on instead of binding `address` here.
    pub(crate) socket: Option<std::net::UdpSocket>,
    pub(crate) alpns: Vec<String>,
    pub(crate) cert_file: PathBuf,
    pub(crate) pkey_file: PathBuf,
    pub(crate) cert_chain: Option<PathBuf>,
    pub(crate) client_cert_verifier: Arc<dyn ClientCertVerifier>,
    pub(crate) stream_handler_factory: Box<dyn StreamHandlerFactory>,
    pub(crate) idle_timeout: Duration,
    pub(crate) keep_alive: Duration,
    pub(crate) max_bidi_streams: u64,
    /// Accept tasks per socket.
    pub(crate) num_listeners: NonZeroU8,
    /// Sockets to bind to `address`; see [`QuinnConfigBuilder::num_sockets`].
    pub(crate) num_sockets: NonZeroUsize,
    pub(crate) metrics_frequency: Duration,
    pub(crate) transport_bits_per_second: usize,
    pub(crate) transport_rtt: usize,
    pub(crate) congestion_algorithm: CongestionAlgorithm,
    /// `None` leaves the window at quinn's own default.
    pub(crate) initial_cwnd: Option<InitialCwndBytes>,
}

impl fmt::Debug for QuinnConfig {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuinnConfig")
            .field("address", &self.address)
            .field("socket", &self.socket.is_some())
            .field("alpns", &self.alpns)
            .field("cert_file", &self.cert_file)
            .field("pkey_file", &self.pkey_file)
            .field("cert_chain", &self.cert_chain)
            .field(
                "stream_handler_factory",
                &self.stream_handler_factory.name(),
            )
            .field("idle_timeout", &self.idle_timeout)
            .field("keep_alive", &self.keep_alive)
            .field("max_bidi_streams", &self.max_bidi_streams)
            .field("num_listeners", &self.num_listeners)
            .field("num_sockets", &self.num_sockets)
            .field("metrics_frequency", &self.metrics_frequency)
            .field("transport_bits_per_second", &self.transport_bits_per_second)
            .field("transport_rtt", &self.transport_rtt)
            .field("congestion_algorithm", &self.congestion_algorithm)
            .field("initial_cwnd", &self.initial_cwnd)
            .finish()
    }
}

/// Flow-control windows of each connection the server accepts, in bytes.
#[lore_macro::test_pub]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TransportWindows {
    /// Bytes a peer may send on a connection that the server has not read yet.
    pub(crate) receive: VarInt,
    /// Bytes a peer may send on one stream that the server has not read yet.
    pub(crate) stream_receive: VarInt,
    /// Bytes the server may have sent on a connection that the peer has not acknowledged yet.
    pub(crate) send: u64,
}

/// A QUIC configuration whose windows can't be set.
#[lore_macro::test_pub]
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum TransportWindowsError {
    /// `max_bidi_streams` is 0, which leaves no stream to share the receive window.
    #[error("max_bidi_streams must be at least 1")]
    NoStreams,
    /// The receive window exceeds the largest value a QUIC variable-length integer holds.
    #[error(
        "transport_bits_per_second {transport_bits_per_second} and transport_rtt {transport_rtt} \
         give a QUIC receive window larger than {max} bytes",
        max = VarInt::MAX
    )]
    WindowTooLarge {
        transport_bits_per_second: usize,
        transport_rtt: usize,
    },
    /// The receive window is smaller than `max_bidi_streams` bytes, so a stream's share is 0 and
    /// no peer could send on any stream.
    #[error(
        "transport_bits_per_second {transport_bits_per_second} and transport_rtt {transport_rtt} \
         give each of the {max_bidi_streams} streams a QUIC receive window of 0 bytes"
    )]
    WindowTooSmall {
        transport_bits_per_second: usize,
        transport_rtt: usize,
        max_bidi_streams: u64,
    },
}

impl QuinnConfig {
    /// The windows use the bandwidth-delay product of `transport_bits_per_second` and
    /// `transport_rtt`. The send window equals the receive window. Each of the `max_bidi_streams`
    /// streams gets an equal share of the receive window, so streams the server stops reading can't
    /// take the credit the other streams need.
    #[lore_macro::test_pub]
    pub(crate) fn transport_windows(&self) -> Result<TransportWindows, TransportWindowsError> {
        if self.max_bidi_streams == 0 {
            return Err(TransportWindowsError::NoStreams);
        }
        let too_large = || TransportWindowsError::WindowTooLarge {
            transport_bits_per_second: self.transport_bits_per_second,
            transport_rtt: self.transport_rtt,
        };
        let receive_bytes = (self.transport_bits_per_second / 8 / 1000)
            .checked_mul(self.transport_rtt)
            .and_then(|bytes| u64::try_from(bytes).ok())
            .ok_or_else(too_large)?;
        let stream_bytes = receive_bytes / self.max_bidi_streams;
        if stream_bytes == 0 {
            return Err(TransportWindowsError::WindowTooSmall {
                transport_bits_per_second: self.transport_bits_per_second,
                transport_rtt: self.transport_rtt,
                max_bidi_streams: self.max_bidi_streams,
            });
        }
        let stream_receive = VarInt::from_u64(stream_bytes).ok().ok_or_else(too_large)?;
        let receive = VarInt::from_u64(receive_bytes).ok().ok_or_else(too_large)?;
        Ok(TransportWindows {
            receive,
            stream_receive,
            send: receive_bytes,
        })
    }
}

#[derive(Default)]
pub struct QuinnConfigBuilder {
    // In observability, what is the label that distinguishes this Quinn
    // server from others?
    pub(crate) server_metrics_name: String,
    pub(crate) address: Option<SocketAddr>,
    pub(crate) socket: Option<std::net::UdpSocket>,
    pub(crate) cert_file: PathBuf,
    pub(crate) pkey_file: PathBuf,
    pub(crate) cert_chain: Option<PathBuf>,
    pub(crate) client_cert_verifier: Option<Arc<dyn ClientCertVerifier>>,
    pub(crate) stream_handler_factory: Option<Box<dyn StreamHandlerFactory>>,
    pub(crate) idle_timeout: Option<Duration>,
    pub(crate) keep_alive: Option<Duration>,
    pub(crate) max_bidi_streams: Option<u64>,
    pub(crate) num_listeners: Option<NonZeroU8>,
    pub(crate) num_sockets: Option<NonZeroUsize>,
    pub(crate) metrics_frequency: Option<Duration>,
    pub(crate) transport_bits_per_second: Option<usize>,
    pub(crate) transport_rtt: Option<usize>,
    pub(crate) congestion_algorithm: Option<CongestionAlgorithm>,
    pub(crate) initial_cwnd: Option<InitialCwndBytes>,
}

pub(crate) const DEFAULT_IDLE_TIMEOUT_MILLIS: u64 = 30_000;
const DEFAULT_KEEP_ALIVE_MILLS: u64 = 500;
const DEFAULT_LISTENERS_COUNT: NonZeroU8 = NonZeroU8::MIN;
/// Sockets bound when none are configured, on a machine with at least as many processors.
const DEFAULT_SOCKETS_COUNT: usize = 16;
const DEFAULT_METRICS_FREQUENCY: Duration = Duration::from_millis(60_000);
const DEFAULT_TRANSPORT_BITS_PER_SECOND: usize = 1_610_612_736; // 1.5 Gibit/s
const DEFAULT_TRANSPORT_RTT: usize = 100; // 100ms

impl QuinnConfigBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn server_metrics_name(mut self, name: &str) -> Self {
        self.server_metrics_name = name.into();
        self
    }

    /// Serve on a UDP socket the caller has already bound, rather than binding [`Self::address`]
    /// here. The socket's own address is then authoritative, so `address` need not be set.
    ///
    /// A `lore://` peer serves QUIC on UDP and gRPC on TCP at one port number, and it cannot get
    /// that pair by choosing a number and binding twice: whichever bind goes second can find the
    /// number taken, and the failure arrives after the first server is already running. Binding
    /// both sockets first — retrying until one number is free on both — and handing them over is
    /// what makes the pair atomic as far as the servers are concerned.
    ///
    /// Note that a socket bound by the caller carries whatever options the caller set, not the
    /// `SO_REUSEPORT` this applies to sockets it binds itself. A caller that wants a port
    /// exclusively should not set it, so that a clash fails instead of silently sharing.
    pub fn socket(mut self, socket: std::net::UdpSocket) -> Self {
        self.socket = Some(socket);
        self
    }

    pub fn address(mut self, address: SocketAddr) -> Self {
        self.address = Some(address);
        self
    }

    pub fn cert_chain(mut self, cert_chain: Option<PathBuf>) -> Self {
        self.cert_chain = cert_chain;
        self
    }

    pub fn cert_file(mut self, cert_file: PathBuf) -> Self {
        self.cert_file = cert_file;
        self
    }

    pub fn pkey_file(mut self, pkey_file: PathBuf) -> Self {
        self.pkey_file = pkey_file;
        self
    }

    pub fn client_cert_verifier(mut self, verifier: Arc<dyn ClientCertVerifier>) -> Self {
        self.client_cert_verifier = Some(verifier);
        self
    }

    pub fn stream_handler_factory(
        mut self,
        stream_handler_factory: Box<dyn StreamHandlerFactory>,
    ) -> Self {
        self.stream_handler_factory = Some(stream_handler_factory);
        self
    }

    pub fn idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = Some(timeout);
        self
    }

    pub fn keep_alive(mut self, keep_alive: Duration) -> Self {
        self.keep_alive = Some(keep_alive);
        self
    }

    pub fn max_bidi_streams(mut self, max_streams: u64) -> Self {
        self.max_bidi_streams = Some(max_streams);
        self
    }

    /// Accept tasks per socket. Defaults to 1, which keeps up, as an accept task only hands each
    /// connection to a task of its own.
    pub fn num_listeners(mut self, num_listeners: NonZeroU8) -> Self {
        self.num_listeners = Some(num_listeners);
        self
    }

    /// UDP sockets to bind to the address with `SO_REUSEPORT`, each with a QUIC endpoint of its
    /// own. Linux hands each datagram to one socket by a hash of its source and destination, which
    /// spreads the clients across the sockets; a client whose address changes can reach another
    /// socket, whose endpoint resets the connection. Defaults to 16, or one per processor on a machine
    /// with fewer. Other platforms, and a socket the caller bound (see [`Self::socket`]), get one.
    pub fn num_sockets(mut self, num_sockets: NonZeroUsize) -> Self {
        self.num_sockets = Some(num_sockets);
        self
    }

    pub fn metrics_frequency(mut self, metric_frequency: Duration) -> Self {
        self.metrics_frequency = Some(metric_frequency);
        self
    }

    pub fn transport_bits_per_second(mut self, bits_per_second: usize) -> Self {
        self.transport_bits_per_second = Some(bits_per_second);
        self
    }

    pub fn transport_rtt(mut self, rtt: usize) -> Self {
        self.transport_rtt = Some(rtt);
        self
    }

    /// The congestion controller governing what this server sends. Defaults to BBR.
    pub fn congestion_algorithm(mut self, congestion_algorithm: CongestionAlgorithm) -> Self {
        self.congestion_algorithm = Some(congestion_algorithm);
        self
    }

    /// The congestion window each accepted connection starts with. Defaults to quinn's own
    /// initial window.
    pub fn initial_cwnd(mut self, initial_cwnd: InitialCwndBytes) -> Self {
        self.initial_cwnd = Some(initial_cwnd);
        self
    }

    pub fn build(self) -> anyhow::Result<QuinnConfig> {
        let stream_handler_factory = self
            .stream_handler_factory
            .ok_or(anyhow!("Stream handler factory was not set"))?;

        let alpns = stream_handler_factory.supported_protocols();
        if alpns.is_empty() {
            return Err(anyhow!("No alpns provided"));
        };

        // A caller-bound socket is the truth about where this serves; asking it beats trusting an
        // `address` set alongside it, which could disagree.
        let address = match &self.socket {
            Some(socket) => socket.local_addr()?,
            None => self.address.ok_or(anyhow!("Address was not set"))?,
        };

        Ok(QuinnConfig {
            server_metrics_name: self.server_metrics_name,
            address,
            socket: self.socket,
            alpns,
            cert_file: self.cert_file,
            pkey_file: self.pkey_file,
            cert_chain: self.cert_chain,
            client_cert_verifier: self
                .client_cert_verifier
                .unwrap_or(Arc::new(NoClientAuth {})),
            stream_handler_factory,
            idle_timeout: self
                .idle_timeout
                .unwrap_or(Duration::from_millis(DEFAULT_IDLE_TIMEOUT_MILLIS)),
            keep_alive: self
                .keep_alive
                .unwrap_or(Duration::from_millis(DEFAULT_KEEP_ALIVE_MILLS)),
            max_bidi_streams: self.max_bidi_streams.unwrap_or(STREAM_COUNT as u64),
            num_listeners: self.num_listeners.unwrap_or(DEFAULT_LISTENERS_COUNT),
            num_sockets: self.num_sockets.unwrap_or_else(|| {
                NonZeroUsize::new(lore_base::runtime::processor_count().min(DEFAULT_SOCKETS_COUNT))
                    .unwrap_or(NonZeroUsize::MIN)
            }),
            metrics_frequency: self.metrics_frequency.unwrap_or(DEFAULT_METRICS_FREQUENCY),
            transport_bits_per_second: self
                .transport_bits_per_second
                .unwrap_or(DEFAULT_TRANSPORT_BITS_PER_SECOND),
            transport_rtt: self.transport_rtt.unwrap_or(DEFAULT_TRANSPORT_RTT),
            congestion_algorithm: self
                .congestion_algorithm
                .unwrap_or(CongestionAlgorithm::Bbr),
            initial_cwnd: self.initial_cwnd,
        })
    }
}

pub(crate) fn crypto_config(config: &QuinnConfig) -> anyhow::Result<rustls::ServerConfig> {
    let mut certs = tls::load_certs(&config.cert_file)?;
    if let Some(chain_path) = &config.cert_chain {
        let chain_certs = tls::load_certs(chain_path)?;
        certs.extend(chain_certs);
    }

    let private_key = tls::load_private_key(&config.pkey_file)?;

    let mut server_config =
        rustls::ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
            .with_client_cert_verifier(config.client_cert_verifier.clone())
            .with_single_cert(certs, private_key)?;

    server_config.alpn_protocols = config
        .alpns
        .iter()
        .map(|alpn| {
            info!("Configuring ALPN: {alpn}");
            alpn.as_bytes().into()
        })
        .collect();

    Ok(server_config)
}
