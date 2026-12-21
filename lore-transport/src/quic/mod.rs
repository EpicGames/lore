// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
pub mod chunk_batch;
pub mod chunking;
pub mod client;
pub mod command_header;
pub mod frame_queue;
pub mod net_runtime;
pub mod response_observer;
#[cfg(not(feature = "test-util"))]
pub(crate) mod response_reader;
#[cfg(feature = "test-util")]
pub mod response_reader;
pub mod slow_response;
pub mod storage_service;

use std::sync::Arc;
use std::sync::Weak;

use command_header::CommandHeader;
use lore_base::types::Partition;
use lore_credential::domain_from_url_str_or_url;
use lore_error_set::prelude::*;
use thiserror::Error;

use crate::auth::AuthEndpoint;
use crate::connection::Connection;
use crate::connection::SuppliedCredentials;
use crate::error::ProtocolError;
use crate::quic::client::CongestionAlgorithm;
use crate::quic::storage_service::client::StorageClient;
use crate::traits::Storage;

pub const PACKET_THRESHOLD: u32 = 3;
pub const TIME_THRESHOLD: f32 = 9.0 / 8.0;
pub const MAX_RTT_MS: u64 = 2000;

pub type QuicOpCode = u8;
pub type QuicErrorStatus = u32;

pub const RESERVED_ERROR_CODE_START: u32 = 200;

/// The application close code of a connection the server closed because one of its streams held
/// more bytes or chunks not yet framed into messages than the stream's cap allows.
pub const HELD_OVER_CAP_CLOSE_CODE: u32 = 1;

/// The most chunks a stream's reader takes from its stream in one read, under one lock of the
/// connection ([`chunk_batch::ChunkBatch`]). The server's reader takes fewer where the room left
/// under a stream's held cap is less. With marked stream frames, a packet that begins inside a
/// message and holds the start of another carries two chunks of its stream, which a read of one
/// chunk at a time would take the lock for twice.
pub const READ_BATCH_CHUNKS: usize = 32;

/// The application close code of a connection closed because its peer marked a message start
/// inside a message ([`chunking::FramingRefusal::MarkInsideMessage`]).
pub const MARK_INSIDE_MESSAGE_CLOSE_CODE: u32 = 2;

/// These are the error status that a service can return.
/// Service-agnostic errors can occur (such as failing to read bytes) surfaced
/// by the server scaffolding, and some errors might be raised by the service
/// implementation, using the common error status or the reserved range.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum QuicServiceError {
    // core service-agnostic errors that can occur from handling requests
    InvalidCommand = 1,
    NotAuthorized = 2,
    Failed = 3,
    NotFound = 4,
    Oversized = 5,
    SlowDown = 100,
    // service specific implementations can use 200-299
    ImplementationReserved = RESERVED_ERROR_CODE_START,
    ImplementationReservedEnd = 299,
}

#[derive(Clone, Debug, Error)]
pub enum QuicClientError {
    #[error("Failed to open bidirectional stream")]
    StreamOpen,
    #[error("The client did not send the message because it is larger than the agreed chunk size")]
    ClientMessageTooBig,
    #[error("Failed to write chunks to stream")]
    WriteChunks,
    #[error("Failed to read chunks from stream")]
    ReadChunks,
    #[error("Server returned error code {0}")]
    ServerError(QuicErrorStatus),
    #[error("Failed writing command to stream")]
    Write,
    #[error("Failed reading response from stream")]
    Read,
    #[error("A cryptography error has occurred that cannot be retried")]
    CrytpoError,
    #[error("Server sent an invalid response: {0:?}")]
    InvalidResponse(CommandHeader),
    #[error("Server sent an unexpected response, command not pending: {0:?}")]
    UnexpectedCommand(CommandHeader),
    #[error("Connection terminated")]
    Terminated,
    #[error("Failed to acquire command permit")]
    Permit,
    #[error("Slow down")]
    SlowDown,
    #[error("Not authorized")]
    NotAuthorized,
    #[error("Not found")]
    NotFound,
    #[error("Oversized fragment rejected by server")]
    Oversized,
    /// The command's session was issued on an earlier connection than the one it would be written
    /// to, which knows another session or none by its id, or on no connection. Raised by the
    /// client, never the server.
    #[error("Session not issued on this connection")]
    StaleSession,
}

#[derive(Debug)]
pub struct UnknownCommand(pub QuicOpCode);

pub async fn storage(
    connection: Weak<Connection>,
    remote_url: &str,
    auth_endpoint: &AuthEndpoint,
    identity: &str,
    partition: Partition,
    credentials: &Arc<SuppliedCredentials>,
    congestion_algorithm: CongestionAlgorithm,
) -> Result<Arc<dyn Storage>, ProtocolError> {
    let remote_domain = domain_from_url_str_or_url(remote_url)
        .internal_with(|| format!("remote {remote_url} is invalid"))?;

    let storage = StorageClient::connect(
        connection,
        remote_url,
        remote_domain,
        auth_endpoint,
        identity,
        partition,
        credentials,
        None,
        congestion_algorithm,
    )
    .await
    .forward_with::<ProtocolError, _>(|| format!("connecting to {remote_url}"))?;

    Ok(storage)
}
