// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Tests for marked stream frames between a storage client and a server: which frames go each way
//! when both accept them and when one side predates them, and a server's mark inside an answer.

use std::time::Duration;

use bytes::Bytes;
use lore_transport::quic::MARK_INSIDE_MESSAGE_CLOSE_CODE;
use lore_transport::quic::QuicClientError;
use lore_transport::quic::client::BoundSession;
use lore_transport::quic::client::ServiceClient;
use lore_transport::quic::client::connect_without_marked_stream_frames;
use lore_transport::quic::client::send_normal;
use lore_transport::quic::storage_service::client::StorageClient;
use lore_transport::traits::Storage;

use super::test_server::ECHO;
use super::test_server::StreamFault;
use super::test_server::TestStorageServer;
use super::test_server::test_address;
use super::test_server::test_partition;
use super::test_server::wait_until;

/// Starts a session and gets four addresses through `client`, then answers the marked stream frames
/// the client's connection sent and received.
async fn exchange_requests(client: &StorageClient) -> (u64, u64) {
    let session_id = client
        .session_start(test_partition(), "test")
        .await
        .expect("session start");
    for index in 0..4 {
        client
            .get(session_id, &test_address(index))
            .await
            .expect("get");
    }
    let stats = client.quic().quinn_connection_stats().await;
    assert!(stats.frame_rx.stream > 0);
    (stats.frame_tx.marked_stream, stats.frame_rx.marked_stream)
}

/// Requests and answers go in marked stream frames when the client and the server both accept
/// them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn marked_frames_go_both_ways_when_the_server_accepts_them() {
    let server = TestStorageServer::start();
    let client = server.connect_client().await;

    let (sent, received) = exchange_requests(&client).await;

    assert!(sent > 0, "the client sent no marked frame");
    assert!(received > 0, "the client received no marked frame");
}

/// A server that predates marked stream frames gets plain ones, and answers in plain ones.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_predates_marked_frames_exchanges_plain_frames() {
    let server = TestStorageServer::start_without_marked_stream_frames();
    let client = server.connect_client().await;

    assert_eq!(exchange_requests(&client).await, (0, 0));
}

/// A client that predates marked stream frames sends plain ones, and gets plain ones back from a
/// server that accepts them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_predates_marked_frames_exchanges_plain_frames() {
    let server = TestStorageServer::start();
    let _plain = connect_without_marked_stream_frames(&server.url);
    let client = server.connect_client().await;

    assert_eq!(exchange_requests(&client).await, (0, 0));
}

/// A server that marks the start of a message inside an answer has the client close the
/// connection, with the code that says why. The echoed payload spans packets, so that the frame
/// before the false mark begins inside the answer and ends at the mark, which then begins a marked
/// frame of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mark_inside_an_answer_closes_the_connection() {
    let server = TestStorageServer::start();
    let client = server.connect_client().await;
    client
        .session_start(test_partition(), "test")
        .await
        .expect("session start");
    let quic = ServiceClient::quic(client.as_ref()).clone();
    server.arm_fault(StreamFault::MarkInsideAnswer);
    let mut chunks = [Bytes::new(), Bytes::from(vec![0x5a; 5000])];

    let answered = tokio::time::timeout(
        Duration::from_secs(10),
        send_normal(quic, ECHO as u8, BoundSession::any(0), true, &mut chunks),
    )
    .await
    .expect("the echo was never answered");

    assert!(
        matches!(answered, Err(QuicClientError::Terminated)),
        "{answered:?}"
    );
    wait_until(
        || {
            server
                .client_close_codes()
                .contains(&u64::from(MARK_INSIDE_MESSAGE_CLOSE_CODE))
        },
        "the client never closed the connection for the mark",
    )
    .await;
}
