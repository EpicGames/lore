// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Marked stream frames over a loopback QUIC connection that loses the packet carrying a message
//! header: the messages after it are framed before the retransmission arrives.
//!
//! The client sends through a [`HoldingSocket`]. Of the burst's data packets, the test discards
//! the first, sends the second, and holds every later one until it releases them. Holding them
//! keeps the retransmission of the lost header from arriving until the test says so: a
//! retransmission cut short carries the header in its first, held part.

use std::sync::Arc;
use std::time::Duration;

use lore_base::lore_spawn;
use lore_transport::quic::QuicOpCode;
use lore_transport::quic::READ_BATCH_CHUNKS;
use lore_transport::quic::chunk_batch::ChunkBatch;
use lore_transport::quic::chunking::ParallelChunking;
use lore_transport::quic::command_header::COMMAND_HEADER_SIZE;
use lore_transport::test_util::holding_socket::HoldingSocket;
use lore_transport::test_util::marked_messages::write_marked_messages;
use quinn::crypto::rustls::QuicClientConfig;
use quinn::crypto::rustls::QuicServerConfig;
use rustls::pki_types::CertificateDer;
use tokio::sync::mpsc;

use crate::quic::storage_service::test_server::self_signed_tls;

/// The payload of the first message of the burst, which fills the first packet and runs into the
/// second.
const FIRST_PAYLOAD: usize = 1500;

/// The payload of each later message of the burst, which all fit in the second packet.
const LATER_PAYLOAD: usize = 100;

/// The opcode of the test's messages, which no one reads.
const OPCODE: QuicOpCode = 1;

/// How long the test waits for messages that should arrive.
const DELIVERY_BUDGET: Duration = Duration::from_secs(10);

/// A transport that accepts marked stream frames and keeps the initial packet size, so the burst
/// falls into packets the same way on every run.
fn transport() -> Arc<quinn::TransportConfig> {
    let mut transport = quinn::TransportConfig::default();
    transport
        .accept_marked_stream_frames()
        .mtu_discovery_config(None);
    Arc::new(transport)
}

/// A loopback server endpoint, and the certificate a client trusts it by.
fn server_endpoint() -> (quinn::Endpoint, CertificateDer<'static>) {
    let (tls, cert) = self_signed_tls();
    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(
        QuicServerConfig::try_from(tls).expect("QUIC server crypto"),
    ));
    server_config.transport_config(transport());
    let endpoint = quinn::Endpoint::server(server_config, "127.0.0.1:0".parse().expect("address"))
        .expect("server endpoint");
    (endpoint, cert)
}

/// A loopback client endpoint sending through a [`HoldingSocket`], trusting `cert`.
fn client_endpoint(cert: CertificateDer<'static>) -> (quinn::Endpoint, Arc<HoldingSocket>) {
    let socket = HoldingSocket::bind_loopback().expect("client socket");
    let mut endpoint = quinn::Endpoint::new_with_abstract_socket(
        quinn::EndpointConfig::default(),
        None,
        socket.clone(),
        Arc::new(quinn::TokioRuntime),
    )
    .expect("client endpoint");
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert).expect("trusted certificate");
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .expect("TLS 1.3")
    .with_root_certificates(roots)
    .with_no_client_auth();
    let mut client_config = quinn::ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(tls).expect("QUIC client crypto"),
    ));
    client_config.transport_config(transport());
    endpoint.set_default_client_config(client_config);
    (endpoint, socket)
}

/// The payload byte of the message of `command_id`, as [`write_marked_messages`] writes it.
fn payload_byte(command_id: u32) -> u8 {
    command_id as u8
}

/// Frames the messages of the stream read without ordering from `recv`, in batches as Lore's
/// readers read them, and sends the command id of each on `framed` once its payload is checked.
async fn read_messages(mut recv: quinn::RecvStream, framed: mpsc::UnboundedSender<u32>) {
    let mut assembler = ParallelChunking::new(COMMAND_HEADER_SIZE, usize::MAX, None);
    let mut messages = Vec::new();
    let mut batch = ChunkBatch::default();
    while let Ok(Some(chunk)) = batch
        .next(&mut recv, usize::MAX, usize::MAX, READ_BATCH_CHUNKS)
        .await
    {
        assembler
            .resolve_into(chunk, &mut messages)
            .expect("chunk accepted");
        for message in messages.drain(..) {
            let command_id = message.header.command_id;
            let payload = message.payload.unwrap_or_default();
            assert!(
                payload.iter().all(|&byte| byte == payload_byte(command_id)),
                "message {command_id} arrived with the wrong payload"
            );
            let _ = framed.send(command_id);
        }
    }
}

/// Receives command ids from `framed` until `wanted` have arrived, failing after the budget.
async fn receive(framed: &mut mpsc::UnboundedReceiver<u32>, wanted: usize) -> Vec<u32> {
    let mut received = Vec::new();
    tokio::time::timeout(DELIVERY_BUDGET, async {
        while received.len() < wanted {
            received.push(framed.recv().await.expect("the reader stopped"));
        }
    })
    .await
    .unwrap_or_else(|_| panic!("only {received:?} of {wanted} messages arrived"));
    received
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn messages_after_a_lost_header_arrive_before_its_retransmission() {
    let (server, cert) = server_endpoint();
    let server_addr = server.local_addr().expect("server address");
    let (client, socket) = client_endpoint(cert);

    let connecting = client.connect(server_addr, "127.0.0.1").expect("connect");
    let (accepted, connection) = tokio::join!(
        async {
            server
                .accept()
                .await
                .expect("incoming")
                .await
                .expect("accepted")
        },
        async { connecting.await.expect("connected") },
    );
    let (mut send, _recv) = connection.open_bi().await.expect("stream");
    write_marked_messages(&mut send, OPCODE, &[(1, 10)]).await;
    let (_server_send, server_recv) = accepted.accept_bi().await.expect("accepted stream");
    let (framed_tx, mut framed) = mpsc::unbounded_channel();
    let reader = lore_spawn!(read_messages(server_recv, framed_tx));
    assert_eq!(receive(&mut framed, 1).await, [1]);

    socket.hold();
    write_marked_messages(
        &mut send,
        OPCODE,
        &[
            (2, FIRST_PAYLOAD),
            (3, LATER_PAYLOAD),
            (4, LATER_PAYLOAD),
            (5, LATER_PAYLOAD),
            (6, LATER_PAYLOAD),
        ],
    )
    .await;
    tokio::time::timeout(DELIVERY_BUDGET, socket.until_held(2))
        .await
        .expect("the client did not send the burst in time");
    socket.discard(0..1);
    socket.send(1..2).expect("send the second packet");

    let mut before_retransmission = receive(&mut framed, 4).await;
    before_retransmission.sort_unstable();
    assert_eq!(before_retransmission, [3, 4, 5, 6]);
    assert!(framed.try_recv().is_err(), "the lost message arrived early");

    socket.release().expect("release the held packets");
    assert_eq!(receive(&mut framed, 1).await, [2]);

    send.finish().expect("finish");
    reader.await.expect("the reader");
    connection.close(0u32.into(), b"done");
    accepted.close(0u32.into(), b"done");
    client.wait_idle().await;
    server.wait_idle().await;
}
