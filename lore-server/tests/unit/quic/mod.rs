// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use std::net::SocketAddr;
use std::net::UdpSocket;

use lore_server::quic::quinn::QuinnConfigBuilder;

mod initial_cwnd;
mod quinn;
mod replication_store_service;
mod storage_service;
mod storage_service_v4;
mod stream_handler;
mod stream_observer;

/// A server configuration builder set to serve on a UDP socket bound here to a free loopback
/// port, and that socket's address.
///
/// The socket is bound without `SO_REUSEPORT`, so a socket that binds its port with that option
/// fails rather than sharing it.
fn config_on_loopback_socket() -> (QuinnConfigBuilder, SocketAddr) {
    let socket = UdpSocket::bind("127.0.0.1:0").expect("Failed to bind a loopback socket");
    let address = socket
        .local_addr()
        .expect("Failed to read the socket's address");
    (QuinnConfigBuilder::new().socket(socket), address)
}
