// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::OnceLock;
use std::time::Duration;

use lore_telemetry::InstrumentProvider;
use lore_transport::quic::response_observer::ObservedResponse;
use lore_transport::quic::response_observer::ResponseObserver;
use lore_transport::quic::slow_response::ReportRateLimit;
use opentelemetry::KeyValue;
use tracing::warn;

use crate::quic::replication_store_service::response_timing::ResponseTimingInstruments;
use crate::quic::replication_store_service::response_timing::exceeds_threshold;
use crate::quic::replication_store_service::response_timing::opcode_and_status_labels;
use crate::quic::replication_store_service::response_timing::opcode_label;
use crate::quic::replication_store_service::response_timing::response_status_label;

/// Slow peer responses logged across every peer this process reads from.
static SLOW_PEER_RESPONSE_REPORTS: ReportRateLimit = ReportRateLimit::new();

struct PeerResponseInstrumentProvider;

impl InstrumentProvider for PeerResponseInstrumentProvider {
    fn namespace(&self) -> &'static str {
        "lore.replication.client"
    }
}

fn instruments() -> &'static ResponseTimingInstruments {
    static INSTANCE: OnceLock<ResponseTimingInstruments> = OnceLock::new();
    INSTANCE.get_or_init(|| ResponseTimingInstruments::new(&PeerResponseInstrumentProvider))
}

/// Records how the responses from one peer's connection arrive, and logs those slow to arrive.
pub struct PeerResponseObserver {
    /// The labels naming the peer, the role of the connection and the client slot it belongs to,
    /// as the peer's other client metrics carry them.
    peer: [KeyValue; 4],
    /// Wait for a request to be written, for its response's header, or for the rest of the
    /// response, above which the response is logged. Unset, no response is logged.
    slow_response_threshold: Option<Duration>,
}

impl PeerResponseObserver {
    pub fn new(peer: [KeyValue; 4], slow_response_threshold: Option<Duration>) -> Self {
        Self {
            peer,
            slow_response_threshold,
        }
    }

    /// The labels a response is recorded under: the peer's, then its opcode and status.
    #[lore_macro::test_pub]
    fn response_labels(&self, response: &ObservedResponse) -> [KeyValue; 6] {
        let [peer_id, locality, replica_type, client_slot] = self.peer.clone();
        let [opcode, response_status] = opcode_and_status_labels(response);
        [
            peer_id,
            locality,
            replica_type,
            client_slot,
            opcode,
            response_status,
        ]
    }

    /// Whether waiting for the request to be written, for the header, or for the rest of the
    /// response, took longer than the threshold. Without a threshold no response is slow.
    #[lore_macro::test_pub]
    fn is_slow(&self, response: &ObservedResponse) -> bool {
        exceeds_threshold(response, self.slow_response_threshold)
    }
}

impl ResponseObserver for PeerResponseObserver {
    fn observe(&self, response: &ObservedResponse, connection: &quinn::Connection) {
        instruments().record(response, &self.response_labels(response));

        if !self.is_slow(response) || !SLOW_PEER_RESPONSE_REPORTS.admit() {
            return;
        }
        let stats = connection.stats();
        warn!(
            peer_id = %self.peer[0].value,
            peer_locality = %self.peer[1].value,
            replica_type = %self.peer[2].value,
            client_slot = %self.peer[3].value,
            opcode = opcode_label(response.opcode),
            response_status = response_status_label(response.error_status),
            payload_bytes = response.payload_bytes,
            stream_index = response.stream_index,
            queue_to_written_ms = response.queue_to_written.as_secs_f64() * 1_000.,
            to_header_ms = response.to_header.as_secs_f64() * 1_000.,
            header_to_last_byte_ms = response.header_to_last_byte.as_secs_f64() * 1_000.,
            cwnd = stats.path.cwnd,
            rtt_ms = stats.path.rtt.as_secs_f64() * 1_000.,
            data_blocked_received = stats.frame_rx.data_blocked,
            stream_data_blocked_received = stats.frame_rx.stream_data_blocked,
            "Slow peer response"
        );
    }
}
