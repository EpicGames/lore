// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use futures::StreamExt;
use lore_base::error::AddressNotFound;
use lore_base::types::Hash;
use lore_transport::error::ProtocolError;
use lore_transport::error::branch_create_error;
use lore_transport::error::branch_push_error;
use lore_transport::error::repository_rename_error;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::Status;
use tonic::service::Routes;
use tower::ServiceBuilder;

mod admin_client;
mod causal_lock_client;
mod environment_client;
mod repository_client;
mod revision_client;
mod storage_client;
mod tcp;

use std::sync::atomic::AtomicUsize;

use lore_transport::grpc::*;

/// A connection that reaches nothing. `with_reconnect` never dials — it only reads the epoch
/// and defers to the supplied rebuild — so the tests drive it entirely offline.
fn test_connection() -> GRPCConnection {
    let endpoint = tonic::transport::Endpoint::from_shared("http://127.0.0.1:1".to_string())
        .expect("test endpoint");
    let channel = ServiceBuilder::new()
        .layer(RequestLoggerLayer {})
        .service(endpoint.connect_lazy());
    GRPCConnection::for_test("http://127.0.0.1:1".parse().expect("test url"), channel)
}

/// Serves `routes` on a loopback listener for the rest of the test, and returns the listener's
/// address.
pub(crate) async fn serve_on_loopback(routes: Routes) -> SocketAddr {
    serve_counting_connections(routes).await.0
}

/// Serves `routes` as [`serve_on_loopback`] does, and returns the listener's address and the
/// number of connections it has accepted.
pub(crate) async fn serve_counting_connections(routes: Routes) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback listener");
    let address = listener.local_addr().expect("the listener's address");
    let accepted = Arc::new(AtomicUsize::new(0));
    let counted = accepted.clone();
    let incoming = TcpListenerStream::new(listener).inspect(move |_| {
        counted.fetch_add(1, Ordering::AcqRel);
    });
    lore_base::lore_spawn!(
        tonic::transport::Server::builder()
            .add_routes(routes)
            .serve_with_incoming(incoming)
    );
    (address, accepted)
}

/// Forwards each connection to `backend`, and cuts the first once `cut` is notified.
pub(crate) async fn cutting_proxy(
    backend: SocketAddr,
    cut: Arc<tokio::sync::Notify>,
) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback listener");
    let address = listener.local_addr().expect("the listener's address");
    lore_base::lore_spawn!(async move {
        let mut cut = Some(cut);
        while let Ok((mut inbound, _)) = listener.accept().await {
            let mut outbound = tokio::net::TcpStream::connect(backend)
                .await
                .expect("reach the backend");
            let cut = cut.take();
            lore_base::lore_spawn!(async move {
                let forward = tokio::io::copy_bidirectional(&mut inbound, &mut outbound);
                match cut {
                    Some(cut) => {
                        tokio::select! {
                            _ = forward => {}
                            () = cut.notified() => {}
                        }
                    }
                    None => {
                        let _ = forward.await;
                    }
                }
            });
        }
    });
    address
}

/// Serves `routes` as [`serve_on_loopback`] does, and returns the listener's address and a
/// channel connected to it through [`RequestLoggerLayer`].
pub(crate) async fn serve_logged(routes: Routes) -> (SocketAddr, Channel) {
    let address = serve_on_loopback(routes).await;
    let channel = tonic::transport::Channel::from_shared(format!("http://{address}"))
        .expect("the server's URL")
        .connect()
        .await
        .expect("connect to the test server");
    (
        address,
        ServiceBuilder::new()
            .layer(RequestLoggerLayer {})
            .service(channel),
    )
}

/// A loopback listener that accepts each connection and keeps it without answering, with its
/// address and the connections it accepted.
pub(crate) async fn unanswering_listener() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback listener");
    let address = listener.local_addr().expect("the listener's address");
    let accepted = Arc::new(AtomicUsize::new(0));
    let counted = accepted.clone();
    lore_base::lore_spawn!(async move {
        let mut kept = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            counted.fetch_add(1, Ordering::SeqCst);
            kept.push(socket);
        }
    });
    (address, accepted)
}

/// A short bound on a connect attempt, for a test that waits one out.
const SHORT_CONNECT_ATTEMPT_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(200);

/// A connect to a remote that accepts the connection and never answers its TLS handshake ends
/// as `Disconnected` once the bound on its attempt has passed.
#[tokio::test]
async fn a_connect_to_a_remote_that_never_answers_ends_as_disconnected() {
    let (address, accepted) = unanswering_listener().await;
    let _bound =
        test_util::set_connect_attempt_timeout(address.port(), SHORT_CONNECT_ATTEMPT_TIMEOUT);

    let started = std::time::Instant::now();
    let connected = tokio::time::timeout(
        CONNECT_ATTEMPT_TIMEOUT * 2,
        connect(std::sync::Weak::new(), &format!("https://{address}"), false),
    )
    .await
    .expect("the connect ends within its limit");
    let waited = started.elapsed();

    assert!(
        matches!(connected, Err(ProtocolError::Disconnected(_))),
        "{:?}",
        connected.err()
    );
    assert!(
        (SHORT_CONNECT_ATTEMPT_TIMEOUT..CONNECT_ATTEMPT_TIMEOUT).contains(&waited),
        "{waited:?}"
    );
    crate::quic::storage_service::test_server::wait_until(
        || accepted.load(Ordering::SeqCst) >= 1,
        "the connect attempt reaches the remote",
    )
    .await;
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
}

/// A connect attempt whose caller's runtime shuts down goes on in its net-runtime task, whose
/// timer that runtime does not hold: the remote's connection stays open past the shutdown, until
/// the attempt ends at [`CONNECT_ATTEMPT_TIMEOUT`].
#[test]
fn a_connect_attempt_outlives_the_runtime_of_its_caller() {
    let remote = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a loopback listener");
    let address = remote.local_addr().expect("the listener's address");
    let caller = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("the caller's runtime");
    caller.spawn(async move {
        let _ = connect(std::sync::Weak::new(), &format!("https://{address}"), false).await;
    });
    remote
        .set_nonblocking(true)
        .expect("a nonblocking listener");
    let accepting = std::sync::Mutex::new(None);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the test's runtime")
        .block_on(crate::quic::storage_service::test_server::wait_until(
            || {
                let accepted = remote.accept().ok();
                let reached = accepted.is_some();
                *accepting.lock().expect("the accepted connection") = accepted;
                reached
            },
            "the connect attempt reaches the remote",
        ));
    let (mut accepted, _) = accepting
        .into_inner()
        .expect("the accepted connection")
        .expect("the connect attempt reaches the remote");
    caller.shutdown_timeout(std::time::Duration::from_secs(1));

    accepted
        .set_nonblocking(false)
        .expect("a blocking connection");
    accepted
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .expect("a read timeout");
    let mut received = [0u8; 4096];
    let closed = loop {
        match std::io::Read::read(&mut accepted, &mut received) {
            Ok(0) => break true,
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => break true,
            Err(_) => break false,
        }
    };
    assert!(
        !closed,
        "the connect attempt ended with its caller's runtime"
    );
}

/// Whether `sites` holds one wait, made in this crate's gRPC client.
pub(crate) fn one_wait_in_the_grpc_client(
    sites: &[&'static std::panic::Location<'static>],
) -> bool {
    matches!(sites, [site] if site.file().replace('\\', "/").ends_with("src/grpc/mod.rs"))
}

/// An operation the remote answers is returned as-is, without reconnecting.
///
/// Matching the QUIC client, where `NotFound` and friends bubble rather than provoking a
/// reconnect: only a lost channel is the transport's business.
#[tokio::test]
async fn a_server_verdict_is_returned_without_reconnecting() {
    let connection = test_connection();
    let rebuilds = AtomicUsize::new(0);

    let result: Result<(), ProtocolError> = with_reconnect(
        &connection,
        || async { Err(ProtocolError::from(lore_base::error::NotFound)) },
        |_| async {
            rebuilds.fetch_add(1, Ordering::Relaxed);
            Ok(())
        },
    )
    .await;

    assert!(
        result.is_err_and(|err| err.is_not_found()),
        "the remote's verdict must reach the caller unchanged",
    );
    assert_eq!(
        rebuilds.load(Ordering::Relaxed),
        0,
        "a verdict is not a lost channel, so nothing should reconnect",
    );
}

/// An acquisition whose open fails because its connection dropped is opened again on the rebuilt
/// connection, while one the server refuses at its entry cap, which the same entries meet on any
/// connection, is returned without reconnecting.
#[tokio::test]
async fn an_acquisition_whose_open_loses_its_connection_is_opened_again() {
    use lore_transport::grpc::causal_lock_client::AcquireFailure;

    let cases: [(fn() -> AcquireFailure, usize); 2] = [
        (
            || AcquireFailure::Failed(lore_base::error::Disconnected.into()),
            2,
        ),
        (|| AcquireFailure::EntryCap(2), 1),
    ];
    for (failure, opens) in cases {
        let connection = test_connection();
        let attempts = AtomicUsize::new(0);
        let rebuilds = AtomicUsize::new(0);

        let result: Result<(), AcquireFailure> = with_reconnect(
            &connection,
            || async {
                if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
                    Err(failure())
                } else {
                    Ok(())
                }
            },
            |_| async {
                rebuilds.fetch_add(1, Ordering::Relaxed);
                Ok(())
            },
        )
        .await;

        assert_eq!(attempts.load(Ordering::Relaxed), opens);
        assert_eq!(rebuilds.load(Ordering::Relaxed), opens - 1);
        assert_eq!(result.is_ok(), opens == 2, "{:?}", result.err());
    }
}

/// A remote that keeps reporting a lost channel is given up on rather than retried forever.
///
/// `GRPCConnection::reconnect` only gives up permanently when it cannot reach the remote at
/// all. One that accepts connections while failing every RPC rebuilds successfully every
/// round, so without this bound the loop would never terminate.
#[tokio::test]
async fn attempts_are_bounded_when_the_channel_never_recovers() {
    let connection = test_connection();
    let attempts = AtomicUsize::new(0);
    let rebuilds = AtomicUsize::new(0);

    let result: Result<(), ProtocolError> = with_reconnect(
        &connection,
        || async {
            attempts.fetch_add(1, Ordering::Relaxed);
            Err(ProtocolError::from(lore_base::error::Disconnected))
        },
        |_| async {
            rebuilds.fetch_add(1, Ordering::Relaxed);
            Ok(())
        },
    )
    .await;

    assert!(
        result.is_err_and(|err| err.is_disconnected()),
        "giving up must report a disconnect",
    );
    assert_eq!(
        attempts.load(Ordering::Relaxed),
        usize::from(MAX_RECONNECTS_PER_OP)
    );
    assert_eq!(
        rebuilds.load(Ordering::Relaxed),
        usize::from(MAX_RECONNECTS_PER_OP)
    );
}

/// A lock call whose attempts run out fails as its last one did, as an unavailable lock store or as
/// a dropped connection, whatever the earlier ones met.
#[tokio::test]
async fn a_lock_call_whose_attempts_run_out_fails_as_the_last_one_did() {
    use lore_transport::error::OriginalLockError;

    for last_unavailable in [true, false] {
        let connection = test_connection();
        let attempts = AtomicUsize::new(0);

        let result: Result<(), OriginalLockError> = with_reconnect(
            &connection,
            || async {
                let last = attempts.fetch_add(1, Ordering::Relaxed) + 1
                    == usize::from(MAX_RECONNECTS_PER_OP);
                Err(if last == last_unavailable {
                    lore_base::error::Unavailable.into()
                } else {
                    lore_base::error::Disconnected.into()
                })
            },
            |_| async { Ok(()) },
        )
        .await;

        let failure = result.expect_err("no attempt succeeds");
        assert_eq!(failure.is_unavailable(), last_unavailable, "{failure:?}");
        assert_eq!(failure.is_disconnected(), !last_unavailable, "{failure:?}");
        assert_eq!(
            attempts.load(Ordering::Relaxed),
            usize::from(MAX_RECONNECTS_PER_OP)
        );
    }
}

/// A lock call whose attempts run out and whose last rebuild then fails, as when the server stops
/// accepting connections, fails with the last attempt's error where that is the unavailable lock
/// store the server answered, and with the rebuild's where the attempt's connection dropped or a
/// cancel ended the rebuild.
#[tokio::test]
async fn a_failed_last_rebuild_does_not_hide_the_last_attempt_s_error() {
    use lore_base::error::Cancelled;
    use lore_base::error::Disconnected;
    use lore_base::error::NotAuthenticated;
    use lore_base::error::Unavailable;
    use lore_transport::error::OriginalLockError;

    type Case = (
        fn() -> OriginalLockError,
        fn() -> ProtocolError,
        fn(&OriginalLockError) -> bool,
    );
    let cases: [Case; 3] = [
        (
            || Unavailable.into(),
            || Disconnected.into(),
            OriginalLockError::is_unavailable,
        ),
        (
            || Unavailable.into(),
            || Cancelled.into(),
            OriginalLockError::is_cancelled,
        ),
        (
            || Disconnected.into(),
            || NotAuthenticated.into(),
            OriginalLockError::is_not_authenticated,
        ),
    ];
    for (attempt, rebuild, expected) in cases {
        let connection = test_connection();
        let attempts = AtomicUsize::new(0);
        let rebuilds = AtomicUsize::new(0);

        let result: Result<(), OriginalLockError> = with_reconnect(
            &connection,
            || async {
                attempts.fetch_add(1, Ordering::Relaxed);
                Err(attempt())
            },
            |_| async {
                if rebuilds.fetch_add(1, Ordering::Relaxed) + 1 < usize::from(MAX_RECONNECTS_PER_OP)
                {
                    Ok(())
                } else {
                    Err(rebuild())
                }
            },
        )
        .await;

        let failure = result.expect_err("no attempt succeeds");
        assert!(expected(&failure), "{failure:?}");
        for made in [&attempts, &rebuilds] {
            assert_eq!(
                made.load(Ordering::Relaxed),
                usize::from(MAX_RECONNECTS_PER_OP)
            );
        }
    }
}

/// A rebuild that fails while attempts are left ends the call with its error, without another attempt.
#[tokio::test]
async fn a_failed_rebuild_returns_its_error() {
    let connection = test_connection();
    let attempts = AtomicUsize::new(0);
    let rebuilds = AtomicUsize::new(0);

    let result: Result<(), ProtocolError> = with_reconnect(
        &connection,
        || async {
            attempts.fetch_add(1, Ordering::Relaxed);
            Err(ProtocolError::from(lore_base::error::Disconnected))
        },
        |_| async {
            rebuilds.fetch_add(1, Ordering::Relaxed);
            Err(ProtocolError::from(lore_base::error::NotAuthenticated))
        },
    )
    .await;

    assert!(
        matches!(&result, Err(err) if err.is_not_authenticated()),
        "{result:?}"
    );
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    assert_eq!(rebuilds.load(Ordering::Relaxed), 1);
}

/// Each attempt reads the epoch afresh, so a later attempt still drives a real reconnect.
///
/// Capturing it once outside the loop is the defect this pins: after the first rebuild the
/// epoch has moved, so every later attempt would hand `reconnect` a stale id, which it reads
/// as "somebody else already reconnected" and returns from without doing anything — no
/// reconnect, no backoff, and no route to giving up.
#[tokio::test]
async fn the_epoch_is_read_afresh_for_every_attempt() {
    let connection = test_connection();
    let seen = parking_lot::Mutex::new(Vec::new());

    let _: Result<(), ProtocolError> = with_reconnect(
        &connection,
        || async { Err(ProtocolError::from(lore_base::error::Disconnected)) },
        |reconnect_id| {
            let (seen, connection) = (&seen, &connection);
            async move {
                seen.lock().push(reconnect_id);
                connection.reconnect.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
        },
    )
    .await;

    let seen = seen.lock().clone();
    assert_eq!(
        seen,
        (1..=u32::from(MAX_RECONNECTS_PER_OP)).collect::<Vec<_>>(),
        "each attempt must observe the epoch left by the previous rebuild",
    );
}

/// A request's future does not hold the rebuild it runs only after a lost channel.
#[tokio::test]
async fn a_request_does_not_hold_its_rebuild() {
    let connection = test_connection();

    let request = with_reconnect(
        &connection,
        || async { Ok::<(), ProtocolError>(()) },
        |_| async {
            let state = [0u8; 4096];
            tokio::task::yield_now().await;
            std::hint::black_box(state);
            Ok(())
        },
    );

    assert!(
        size_of_val(&request) < 4096,
        "a request holds {} bytes, its rebuild among them",
        size_of_val(&request)
    );
}

fn missing_address() -> AddressNotFound {
    AddressNotFound {
        address: std::array::from_fn(|index| index as u8),
    }
}

/// The address survives the round trip, so a caller can name the fragment
/// the peer is missing.
#[test]
fn a_missing_address_round_trips_through_a_status() {
    let status = Status::from(ProtocolError::from(missing_address()));
    assert_eq!(status.code(), tonic::Code::FailedPrecondition);

    let error = ProtocolError::from(status);
    assert_eq!(
        error.as_address_not_found().map(|error| error.address),
        Some(missing_address().address),
    );
}

/// A cancel of the call answers a peer with `CANCELLED`, and a peer's `CANCELLED` is not read as a
/// cancel of the call.
#[test]
fn a_cancel_is_cancelled_on_the_wire_and_a_peers_cancelled_is_not_a_cancel() {
    let status = Status::from(ProtocolError::from(lore_base::error::Cancelled));
    assert_eq!(status.code(), tonic::Code::Cancelled);

    let error = ProtocolError::from(status);
    assert!(!error.is_cancelled(), "{error:?}");
}

/// The details are a trailer, so the round trip has to hold across the
/// headers a peer actually reads.
#[test]
fn a_missing_address_round_trips_through_the_headers() {
    let mut headers = http::HeaderMap::new();
    Status::from(ProtocolError::from(missing_address()))
        .add_header(&mut headers)
        .expect("encode the status");

    let status = Status::from_header_map(&headers).expect("decode the status");
    let error = ProtocolError::from(status);
    assert_eq!(
        error.as_address_not_found().map(|error| error.address),
        Some(missing_address().address),
    );
}

/// `Unauthenticated` maps to `NotAuthenticated`.
#[test]
fn unauthenticated_maps_to_not_authenticated() {
    let error = ProtocolError::from(Status::unauthenticated("authorization header required"));
    assert!(error.is_not_authenticated(), "{error:?}");
}

/// The error hyper gives a request queued on a connection that closes before taking it.
pub(crate) async fn unsent_request_error() -> hyper::Error {
    let (io, _peer) = tokio::io::duplex(1 << 16);
    let (mut sender, connection) = hyper::client::conn::http2::handshake(
        hyper_util::rt::TokioExecutor::new(),
        hyper_util::rt::TokioIo::new(io),
    )
    .await
    .expect("an HTTP/2 handshake");
    let response = sender.send_request(http::Request::new(String::new()));
    drop(connection);
    response
        .await
        .expect_err("a request on a closed connection fails")
}

/// A call hyper cancels before it is sent is `Disconnected`, and a cancellation from the remote is
/// not. A repository rename cancelled unsent is also `Disconnected`, while a remote cancellation
/// reports an incomplete rename.
#[tokio::test]
async fn a_call_cancelled_unsent_is_disconnected() {
    let unsent = Status::from_error(Box::new(unsent_request_error().await));
    assert_eq!(unsent.code(), tonic::Code::Cancelled);
    let error = ProtocolError::from(unsent);
    assert!(error.is_disconnected(), "{error:?}");

    let error = ProtocolError::from(Status::cancelled("cancelled by the remote"));
    assert!(!error.is_disconnected(), "{error:?}");

    let unsent = Status::from_error(Box::new(unsent_request_error().await));
    let rename = rename_error(unsent);
    assert!(rename.is_disconnected(), "{rename:?}");

    let rename = rename_error(Status::cancelled("cancelled by the remote"));
    assert!(rename.is_repository_rename_incomplete(), "{rename:?}");
}

/// A failed call may have run where the remote answered it or its stream was reset, and not where the
/// remote throttled it, where its connection closed before it took the call, nor where nothing
/// listens at the remote's address.
#[tokio::test]
async fn a_call_that_never_reached_the_remote_has_not_run() {
    use lore_proto::lock::UnlockRequest;
    use lore_proto::lock::lock_service_client::LockServiceClient;
    use lore_transport::error::may_have_run;

    assert!(may_have_run(&Status::unavailable("going away")));

    let mut exhausted = Status::resource_exhausted("too many requests");
    assert!(!may_have_run(&exhausted), "{exhausted:?}");
    exhausted.set_source(Arc::new(std::io::Error::other("the stream was reset")));
    assert!(may_have_run(&exhausted), "{exhausted:?}");

    let unsent = Status::from_error(Box::new(unsent_request_error().await));
    assert!(!may_have_run(&unsent), "{unsent:?}");

    let refused = LockServiceClient::new(channel_nobody_answers())
        .unlock(UnlockRequest::default())
        .await
        .expect_err("nothing listens there");
    assert!(!may_have_run(&refused), "{refused:?}");
}

/// A channel to an address where nothing listens.
fn channel_nobody_answers() -> tonic::transport::Channel {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
    let address = listener.local_addr().expect("the listener's address");
    tonic::transport::Endpoint::from_shared(format!("http://{address}"))
        .expect("the endpoint")
        .connect_lazy()
}

/// Answers each request on the first connection to `listener`, over HTTP/2: the first by resetting
/// its stream with `ENHANCE_YOUR_CALM`, and each later one with the gRPC status `NOT_FOUND`.
async fn reset_then_answer_not_found(listener: tokio::net::TcpListener) -> std::io::Result<()> {
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;
    const DATA: u8 = 0;
    const HEADERS: u8 = 1;
    const RST_STREAM: u8 = 3;
    const SETTINGS: u8 = 4;
    const END_STREAM: u8 = 1;
    const END_HEADERS: u8 = 4;
    const ACK: u8 = 1;
    fn frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
        let length = u32::try_from(payload.len()).expect("a short payload");
        let mut frame = length.to_be_bytes()[1..].to_vec();
        frame.extend([kind, flags]);
        frame.extend(stream.to_be_bytes());
        frame.extend(payload);
        frame
    }

    let (mut client, _) = listener.accept().await?;
    client.write_all(&frame(SETTINGS, 0, 0, &[])).await?;
    client.read_exact(&mut [0; 24]).await?;
    loop {
        let mut header = [0; 9];
        client.read_exact(&mut header).await?;
        let [a, b, c, kind, flags, stream @ ..] = header;
        let mut payload = vec![0; u32::from_be_bytes([0, a, b, c]) as usize];
        client.read_exact(&mut payload).await?;
        let stream = u32::from_be_bytes(stream);
        if kind == SETTINGS && flags & ACK == 0 {
            client.write_all(&frame(SETTINGS, ACK, 0, &[])).await?;
        } else if kind == DATA && flags & END_STREAM != 0 {
            let answer = if stream == 1 {
                let enhance_your_calm = 11u32.to_be_bytes();
                frame(RST_STREAM, 0, stream, &enhance_your_calm)
            } else {
                let headers =
                    b"\x88\x00\x0ccontent-type\x10application/grpc\x00\x0bgrpc-status\x015";
                frame(HEADERS, END_STREAM | END_HEADERS, stream, headers)
            };
            client.write_all(&answer).await?;
        }
    }
}

/// An unlock whose stream was reset as for too many requests is sent again, as a throttled one is,
/// and is kept as one that may have released the locks, so that a caller told next that there is no
/// lock knows of it.
#[tokio::test]
async fn an_unlock_whose_stream_was_reset_is_kept_as_unknown() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a free port");
    let address = listener.local_addr().expect("the listener's address");
    let mut server = tokio::task::JoinSet::new();
    lore_base::lore_spawn!(server, reset_then_answer_not_found(listener));
    let channel = tonic::transport::Endpoint::from_shared(format!("http://{address}"))
        .expect("the endpoint")
        .connect_lazy();
    let lock = lore_transport::grpc::lock_client::LockService::new(
        tower::Layer::layer(&RequestLoggerLayer {}, channel),
        lore_base::types::RepositoryId::default(),
        Arc::new(parking_lot::RwLock::new(GRPCAuth::default())),
    );
    let unknown = parking_lot::Mutex::new(None);

    let released = lock
        .unlock(&[lore_base::types::LockResource::default()], &unknown)
        .await
        .expect("the request sent again is answered");

    assert!(released.is_empty());
    assert!(unknown.into_inner().is_some_and(|err| err.is_slow_down()));
}

/// An unlock that never reached the remote fails as disconnected and isn't kept as one that may have
/// released the locks.
#[tokio::test]
async fn an_unlock_that_never_reached_the_remote_is_not_kept_as_unknown() {
    let lock = lore_transport::grpc::lock_client::LockService::new(
        tower::Layer::layer(&RequestLoggerLayer {}, channel_nobody_answers()),
        lore_base::types::RepositoryId::default(),
        Arc::new(parking_lot::RwLock::new(GRPCAuth::default())),
    );
    let unknown = parking_lot::Mutex::new(None);

    let failed = lock
        .unlock(&[lore_base::types::LockResource::default()], &unknown)
        .await
        .expect_err("nothing listens there");

    assert!(failed.is_disconnected(), "{failed:?}");
    assert!(unknown.into_inner().is_none());
}

/// A refusal keeps the remote's reason for it on its trace.
#[test]
fn a_refusal_keeps_the_remotes_reason_on_its_trace() {
    for status in [
        Status::unauthenticated("the token expired"),
        Status::permission_denied("the token expired"),
    ] {
        let error = ProtocolError::from(status);
        assert!(
            error.trace().locations().iter().any(|location| location
                .context()
                .is_some_and(|context| context.contains("the token expired"))),
            "{error:?}"
        );
    }
}

/// A slow down keeps the remote's reason on its trace, as a refusal does.
#[test]
fn a_slow_down_keeps_the_remotes_reason_on_its_trace() {
    let error = ProtocolError::from(Status::resource_exhausted("use branch info"));
    assert!(error.is_slow_down(), "{error:?}");
    assert!(
        error.trace().locations().iter().any(|location| location
            .context()
            .is_some_and(|context| context.contains("use branch info"))),
        "{error:?}"
    );
}

/// A refusal the remote gives no reason for adds no context to the trace.
#[test]
fn a_refusal_without_a_reason_adds_no_context() {
    for status in [Status::unauthenticated(""), Status::permission_denied("")] {
        let error = ProtocolError::from(status);
        assert!(
            error
                .trace()
                .locations()
                .iter()
                .all(|location| location.context().is_none()),
            "{error:?}"
        );
    }
}

/// `NotFound` names an absent object, which a caller recovers from by
/// creating it, and never an address.
#[test]
fn a_not_found_is_never_read_as_an_address() {
    let status = Status::with_details(
        tonic::Code::NotFound,
        "Branch not found",
        Bytes::copy_from_slice(&missing_address().address),
    );

    let error = ProtocolError::from(status);
    assert!(error.is_not_found(), "{error:?}");
}

/// A rejection naming no address is one of the other conditions the code
/// carries, so it stays an opaque failure.
#[test]
fn a_failed_precondition_without_details_is_not_an_address() {
    let error = ProtocolError::from(Status::failed_precondition(
        "Branch push is not a fast-forward",
    ));
    assert!(error.is_internal(), "{error:?}");
}

/// A branch push the remote refuses as not a fast-forward, or as a fast-forward merge that
/// conflicts, and marks so, is `BranchAdvanced`. One it refuses for a missing fragment names the
/// fragment, and another status maps as any call's does.
#[test]
fn a_refused_branch_push_is_branch_advanced() {
    let refused = branch_push_error(branch_advanced_status(
        Hash::from([3; 32]),
        "Branch push is not a fast-forward",
    ));
    let missing = branch_push_error(Status::from(ProtocolError::from(missing_address())));
    let unavailable = branch_push_error(Status::unavailable("restarting"));

    assert!(
        refused.is_branch_advanced()
            && missing.is_address_not_found()
            && unavailable.is_disconnected(),
        "{refused:?}; {missing:?}; {unavailable:?}"
    );
}

/// A branch push refused with `FAILED_PRECONDITION` and no mark, as a pre-push hook or an older
/// Lore Server refuses it, is no `BranchAdvanced`.
#[test]
fn an_unmarked_refusal_of_a_branch_push_is_internal() {
    let refused = branch_push_error(Status::failed_precondition("refused by a hook"));

    assert!(refused.is_internal(), "{refused:?}");
}

/// A branch create the remote refuses with `FAILED_PRECONDITION` and no details, as Lore Server
/// refuses a branch in a purged scope, is `InvalidArguments`. One it refuses for a missing fragment
/// is `AddressNotFound`, and another status maps as any call's does.
#[test]
fn a_refused_branch_create_is_invalid_arguments() {
    let refused = branch_create_error(Status::failed_precondition("the scope is purged"));
    let missing = branch_create_error(Status::from(ProtocolError::from(missing_address())));
    let unavailable = branch_create_error(Status::unavailable("restarting"));
    let internal = branch_create_error(Status::internal("store write failed"));

    assert!(
        refused.is_invalid_arguments()
            && missing.is_address_not_found()
            && unavailable.is_disconnected()
            && internal.is_internal(),
        "{refused:?}; {missing:?}; {unavailable:?}; {internal:?}"
    );
}

fn rename_error(status: Status) -> lore_transport::error::RepositoryRenameError {
    repository_rename_error(status, lore_base::types::RepositoryId::default())
}

/// A remote without the rename RPC, or whose registry has no rename, answers `UNIMPLEMENTED`,
/// which is `NotSupported`.
#[test]
fn an_unimplemented_rename_is_not_supported() {
    let error = rename_error(Status::unimplemented("no rename"));

    assert!(error.is_not_supported(), "{error:?}");
}

/// A name the remote refuses is `InvalidArguments`.
#[test]
fn a_refused_name_is_invalid_arguments() {
    let error = rename_error(Status::invalid_argument("the name is reserved"));

    assert!(error.is_invalid_arguments(), "{error:?}");
}

/// A rename the remote can have stopped after its checks passed, `ABORTED` for a concurrent
/// change, `INTERNAL` for a failed store write, and `CANCELLED` or `DEADLINE_EXCEEDED` for a
/// stopped handler, is `RepositoryRenameIncomplete`, naming the repository by its ID.
#[test]
fn a_rename_stopped_after_its_checks_is_incomplete() {
    let id = lore_base::types::RepositoryId::from([7; 16]);
    for status in [
        Status::aborted("the name changed"),
        Status::internal("store write failed"),
        Status::cancelled("handler timeout"),
        Status::deadline_exceeded("deadline"),
    ] {
        let error = repository_rename_error(status, id);

        assert!(
            matches!(
                &error,
                lore_transport::error::RepositoryRenameError::RepositoryRenameIncomplete(incomplete)
                    if incomplete.repository == id.to_string()
            ),
            "{error:?}"
        );
    }
}

/// A rename refused before any change maps as any call's refusal does.
#[test]
fn a_refused_rename_maps_as_any_call() {
    let missing = rename_error(Status::not_found("no such repository"));
    let denied = rename_error(Status::permission_denied("not an administrator"));
    let held = rename_error(Status::already_exists("name held by another repository"));
    let unavailable = rename_error(Status::unavailable("restarting"));

    assert!(
        missing.is_not_found()
            && denied.is_not_authorized()
            && held.is_already_exists()
            && unavailable.is_disconnected(),
        "{missing:?}; {denied:?}; {held:?}; {unavailable:?}"
    );
}

/// Details of any other length are not guessed at.
#[test]
fn details_of_another_length_are_not_read_as_an_address() {
    let status = Status::with_details(
        tonic::Code::FailedPrecondition,
        "Missing fragment",
        Bytes::from_static(&[1, 2, 3]),
    );

    let error = ProtocolError::from(status);
    assert!(error.is_internal(), "{error:?}");
}

fn authorization_header(auth: GRPCAuth) -> Option<String> {
    let mut interceptor = AuthnInterceptor {
        auth: std::sync::Arc::new(parking_lot::RwLock::new(auth)),
    };
    let request = tonic::service::Interceptor::call(&mut interceptor, tonic::Request::new(()))
        .expect("the interceptor accepts the request");
    request
        .metadata()
        .get("authorization")
        .map(|value| value.to_str().expect("an ASCII header").to_string())
}

/// The repository service sends the authentication token, and the authorization token when there
/// is none: a caller that supplied only an access token presents it.
#[test]
fn the_authn_interceptor_falls_back_to_the_authorization_token() {
    let both = GRPCAuth {
        authentication_token: "identity".to_string(),
        authorization_token: "access".to_string(),
        ..Default::default()
    };
    let access_only = GRPCAuth {
        authorization_token: "access".to_string(),
        ..Default::default()
    };

    assert_eq!(
        authorization_header(both).as_deref(),
        Some("Bearer identity")
    );
    assert_eq!(
        authorization_header(access_only).as_deref(),
        Some("Bearer access")
    );
    assert_eq!(authorization_header(GRPCAuth::default()), None);
}
