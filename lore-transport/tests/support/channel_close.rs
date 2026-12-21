// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! What a loopback listener reads of a gRPC channel's connection once the channel closes it: when
//! the channel is dropped and its connection ends as HTTP/2 ends one, or when the runtime the
//! channel ran on is dropped with its tasks, as a process's runtime is at its exit.
//!
//! Lives under `tests/support/` so cargo does not build it as a test target of its own; each test
//! binary pulls it in with `#[path]`.

use std::io::Read;
use std::time::Duration;

use lore_proto::lore::revision::v1 as proto;
use lore_proto::lore::revision::v1::revision_service_client::RevisionServiceClient;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tonic::transport::Channel;
use tonic::transport::Endpoint;

/// How long the listener waits for each part of the connection.
const PATIENCE: Duration = Duration::from_secs(10);

/// The bytes an HTTP/2 client sends first on a connection.
const HTTP2_PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// Connects a channel with `connect` to a loopback listener, on a runtime of its own, then drops
/// the channel and the runtime once the listener has read the connection's HTTP/2 preface.
/// Returns what the listener's read to the end of the connection returns: the bytes read where
/// the stream ended, or the error that ended it.
pub fn read_after_the_runtime_drops<F, Fut>(connect: F) -> std::io::Result<usize>
where
    F: FnOnce(Endpoint) -> Fut,
    Fut: Future<Output = Result<Channel, tonic::transport::Error>>,
{
    let runtime = runtime();
    let (channel, accepted) = runtime.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback listener");
        let channel = connect(endpoint_of(&listener))
            .await
            .expect("the channel connects");
        let accepted = accepted_past_the_preface(&listener, channel.clone()).await;
        (channel, accepted)
    });
    let accepted = accepted.into_std().expect("the accepted connection");
    // Before the close: macOS refuses to set an option on a connection its peer has reset.
    accepted
        .set_nonblocking(false)
        .expect("a blocking connection");
    accepted
        .set_read_timeout(Some(PATIENCE))
        .expect("a read timeout");
    drop(channel);
    drop(runtime);
    (&accepted).read_to_end(&mut Vec::new())
}

/// Connects a channel with `connect` to a loopback listener, on a runtime of its own, then drops
/// the channel once the listener has read the connection's HTTP/2 preface, and lets the runtime
/// run the connection to its end. Returns what the listener's read to the end of the connection
/// returns: the bytes read where the stream ended, or the error that ended it.
pub fn read_after_the_channel_closes<F, Fut>(connect: F) -> std::io::Result<usize>
where
    F: FnOnce(Endpoint) -> Fut,
    Fut: Future<Output = Result<Channel, tonic::transport::Error>>,
{
    runtime().block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback listener");
        let channel = connect(endpoint_of(&listener))
            .await
            .expect("the channel connects");
        let mut accepted = accepted_past_the_preface(&listener, channel).await;
        tokio::time::timeout(PATIENCE, accepted.read_to_end(&mut Vec::new()))
            .await
            .expect("the connection ends in time")
    })
}

/// Fails unless `read`, the end of a connection's stream as [`read_after_the_runtime_drops`] or
/// [`read_after_the_channel_closes`] returns it, is a reset.
pub fn assert_reset(read: std::io::Result<impl std::fmt::Debug>) {
    match read {
        Ok(bytes) => {
            panic!("the connection ended its stream after {bytes:?} bytes, not with a reset")
        }
        Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset, "{error}"),
    }
}

/// A runtime of the test's own, on the calling thread.
fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
}

/// An endpoint that names `listener`.
fn endpoint_of(listener: &TcpListener) -> Endpoint {
    let address = listener.local_addr().expect("the listener's address");
    Endpoint::from_shared(format!("http://{address}")).expect("an endpoint")
}

/// The connection `listener` accepts from `channel`, once it has read the connection's HTTP/2
/// preface. Sends a call over `channel`, which the listener never answers, so that a channel that
/// connects at its first call connects too, and drops the call and `channel` before it returns.
async fn accepted_past_the_preface(listener: &TcpListener, channel: Channel) -> TcpStream {
    let mut client = RevisionServiceClient::new(channel);
    let call = client.branch_get(proto::BranchGetRequest::default());
    let preface = async {
        let (mut accepted, _) = listener
            .accept()
            .await
            .expect("the listener accepts the connection");
        let mut preface = [0; HTTP2_PREFACE.len()];
        accepted
            .read_exact(&mut preface)
            .await
            .expect("the connection's preface");
        assert_eq!(&preface, HTTP2_PREFACE);
        accepted
    };
    tokio::time::timeout(PATIENCE, async {
        tokio::select! {
            accepted = preface => accepted,
            answer = call => panic!("the listener answers no call, yet it ended: {answer:?}"),
        }
    })
    .await
    .expect("the listener reads the connection's preface in time")
}
