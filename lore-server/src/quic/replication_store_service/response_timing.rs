// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::time::Duration;

use lore_telemetry::InstrumentProvider;
use lore_transport::quic::QuicErrorStatus;
use lore_transport::quic::QuicServiceError;
use lore_transport::quic::response_observer::ObservedResponse;
use opentelemetry::KeyValue;
use opentelemetry::metrics::Histogram;

use crate::quic::RESPONSE_DURATION_MS_BUCKETS;
use crate::quic::replication_store_service::Command;
use crate::quic::replication_store_service::ReplicationServiceErrorCode;
use crate::quic::replication_store_service::server::command_name;

#[lore_macro::test_pub]
const OPCODE_LABEL_KEY: &str = "opcode";
#[lore_macro::test_pub]
const RESPONSE_STATUS_LABEL_KEY: &str = "response_status";

/// How a replication service client's requests were sent and their responses arrived, recorded
/// under the namespace of the provider the instruments were made from.
pub(crate) struct ResponseTimingInstruments {
    /// From a request being queued for its stream until it has been written.
    queue_to_written: Histogram<f64>,
    /// From a request being written until its response's header has arrived.
    to_header: Histogram<f64>,
    header_to_last_byte: Histogram<f64>,
}

impl ResponseTimingInstruments {
    pub(crate) fn new(provider: &impl InstrumentProvider) -> Self {
        Self {
            queue_to_written: provider.latency_histogram_ms_with_boundaries(
                "request.queue_to_written",
                RESPONSE_DURATION_MS_BUCKETS.to_vec(),
            ),
            to_header: provider.latency_histogram_ms_with_boundaries(
                "response.time_to_header",
                RESPONSE_DURATION_MS_BUCKETS.to_vec(),
            ),
            header_to_last_byte: provider.latency_histogram_ms_with_boundaries(
                "response.header_to_last_byte",
                RESPONSE_DURATION_MS_BUCKETS.to_vec(),
            ),
        }
    }

    pub(crate) fn record(&self, response: &ObservedResponse, labels: &[KeyValue]) {
        self.queue_to_written
            .record(response.queue_to_written.as_secs_f64() * 1_000., labels);
        self.to_header
            .record(response.to_header.as_secs_f64() * 1_000., labels);
        self.header_to_last_byte
            .record(response.header_to_last_byte.as_secs_f64() * 1_000., labels);
    }
}

/// Whether waiting for the request to be written, for the header, or for the rest of the
/// response, took longer than `threshold`. Without a threshold no response is slow.
pub(crate) fn exceeds_threshold(response: &ObservedResponse, threshold: Option<Duration>) -> bool {
    threshold.is_some_and(|threshold| {
        response
            .queue_to_written
            .max(response.to_header)
            .max(response.header_to_last_byte)
            > threshold
    })
}

/// The labels naming a response's opcode and status.
pub(crate) fn opcode_and_status_labels(response: &ObservedResponse) -> [KeyValue; 2] {
    [
        KeyValue::new(OPCODE_LABEL_KEY, opcode_label(response.opcode)),
        KeyValue::new(
            RESPONSE_STATUS_LABEL_KEY,
            response_status_label(response.error_status),
        ),
    ]
}

pub(crate) fn opcode_label(opcode: u8) -> &'static str {
    Command::try_from(opcode).map_or("unknown", |command| command_name(&command))
}

/// The label of each error status a replication service answers with: its own errors, and those
/// any QUIC service answers, such as a refusal for want of a permit.
const ERROR_STATUS_LABELS: [(QuicErrorStatus, &str); 11] = [
    (
        ReplicationServiceErrorCode::Internal as QuicErrorStatus,
        "internal",
    ),
    (
        ReplicationServiceErrorCode::AddressNotFound as QuicErrorStatus,
        "address_not_found",
    ),
    (
        ReplicationServiceErrorCode::SlowDown as QuicErrorStatus,
        "replication_slow_down",
    ),
    (
        ReplicationServiceErrorCode::PayloadNotFound as QuicErrorStatus,
        "payload_not_found",
    ),
    (
        ReplicationServiceErrorCode::Oversized as QuicErrorStatus,
        "replication_oversized",
    ),
    (
        QuicServiceError::InvalidCommand as QuicErrorStatus,
        "invalid_command",
    ),
    (
        QuicServiceError::NotAuthorized as QuicErrorStatus,
        "not_authorized",
    ),
    (QuicServiceError::Failed as QuicErrorStatus, "failed"),
    (QuicServiceError::NotFound as QuicErrorStatus, "not_found"),
    (QuicServiceError::Oversized as QuicErrorStatus, "oversized"),
    (QuicServiceError::SlowDown as QuicErrorStatus, "slow_down"),
];

/// `ok` for a successful response, otherwise the error its status names.
#[lore_macro::test_pub]
pub(crate) fn response_status_label(error_status: Option<QuicErrorStatus>) -> &'static str {
    let Some(status) = error_status else {
        return "ok";
    };
    ERROR_STATUS_LABELS
        .iter()
        .find(|(code, _)| *code == status)
        .map_or("other_error", |(_, label)| label)
}
