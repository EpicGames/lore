// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! TCP connections of the gRPC channels this crate opens that end with a reset, which
//! `LORE_TCP_ZERO_LINGER` asks for.

use std::pin::Pin;
use std::sync::LazyLock;
use std::task::Context;
use std::task::Poll;

use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tonic::transport::Endpoint;
use tower::BoxError;
use tower::Service;

/// Environment variable that has the process open the TCP connections of the gRPC channels this
/// crate opens with [`ZeroLingerConnector`]: `1`, or `true` in any letter case. Read once per
/// process.
pub const ZERO_LINGER_ENV: &str = "LORE_TCP_ZERO_LINGER";

static ZERO_LINGER: LazyLock<bool> = LazyLock::new(|| {
    std::env::var(ZERO_LINGER_ENV)
        .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
});

/// Whether the process opens the TCP connections of the gRPC channels this crate opens with
/// [`ZeroLingerConnector`], as `LORE_TCP_ZERO_LINGER` says.
pub fn zero_linger() -> bool {
    *ZERO_LINGER
}

/// What tonic's own connector answers a connect with.
type HttpConnected = Result<TokioIo<TcpStream>, <HttpConnector as Service<http::Uri>>::Error>;

/// [`with_zero_linger`], as the connector's future names it.
type WithZeroLinger = fn(HttpConnected) -> Result<TokioIo<ZeroLingerStream>, BoxError>;

/// Opens the TCP connections of a gRPC channel as tonic's own connector does, with the no-delay,
/// keep-alive and connect-timeout settings of the channel's endpoint, as [`ZeroLingerStream`]s.
/// Closing such a connection ends it with a reset (RST) and no FIN, which leaves no `TIME_WAIT`
/// on either side and discards what the connection hasn't sent yet. It's for test machines whose
/// clients open many short-lived connections to a local server, where the ports held in
/// `TIME_WAIT` run out, and not for production use.
///
/// A channel over it bounds the name lookup, the TCP connect and the TLS handshake together by
/// the endpoint's connect timeout, which tonic's own connector applies to the TCP connect alone.
#[derive(Clone)]
pub struct ZeroLingerConnector {
    http: HttpConnector,
}

impl ZeroLingerConnector {
    /// A connector with the TCP settings `endpoint` holds: no delay, keep-alive and the connect
    /// timeout.
    pub fn new(endpoint: &Endpoint) -> Self {
        let mut http = HttpConnector::new();
        http.enforce_http(false);
        http.set_nodelay(endpoint.get_tcp_nodelay());
        http.set_keepalive(endpoint.get_tcp_keepalive());
        http.set_keepalive_interval(endpoint.get_tcp_keepalive_interval());
        http.set_keepalive_retries(endpoint.get_tcp_keepalive_retries());
        http.set_connect_timeout(endpoint.get_connect_timeout());
        Self { http }
    }
}

impl Service<http::Uri> for ZeroLingerConnector {
    type Response = TokioIo<ZeroLingerStream>;
    type Error = BoxError;
    type Future =
        futures::future::Map<<HttpConnector as Service<http::Uri>>::Future, WithZeroLinger>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.http.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, uri: http::Uri) -> Self::Future {
        futures::FutureExt::map(self.http.call(uri), with_zero_linger as WithZeroLinger)
    }
}

/// The connection `connected` holds, with `SO_LINGER` set to zero.
fn with_zero_linger(connected: HttpConnected) -> Result<TokioIo<ZeroLingerStream>, BoxError> {
    let stream = connected?.into_inner();
    stream.set_zero_linger()?;
    Ok(TokioIo::new(ZeroLingerStream(stream)))
}

/// A TCP connection with `SO_LINGER` set to zero, whose shutdown only flushes and leaves its
/// write side open. HTTP/2 shuts a connection's write side down when it ends the connection,
/// which sends a FIN, and the peer's FIN in answer leaves the connection in `TIME_WAIT` before it
/// is closed. Closing is its only end, which sends a reset and no FIN.
#[lore_macro::test_pub]
pub struct ZeroLingerStream(TcpStream);

impl tokio::io::AsyncRead for ZeroLingerStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for ZeroLingerStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffers: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().0).poll_write_vectored(cx, buffers)
    }

    fn is_write_vectored(&self) -> bool {
        tokio::io::AsyncWrite::is_write_vectored(&self.0)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(cx)
    }
}
