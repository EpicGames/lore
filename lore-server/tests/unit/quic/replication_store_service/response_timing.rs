// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore_server::quic::replication_store_service::response_timing::*;
use lore_transport::quic::QuicServiceError;

mod response_status_label {
    use super::*;

    #[test]
    fn a_refusal_any_service_answers_is_labelled_by_its_error() {
        assert_eq!(
            response_status_label(Some(QuicServiceError::SlowDown as u32)),
            "slow_down"
        );
        assert_eq!(
            response_status_label(Some(QuicServiceError::NotFound as u32)),
            "not_found"
        );
    }

    #[test]
    fn a_status_no_service_defines_is_another_error() {
        assert_eq!(response_status_label(Some(299)), "other_error");
    }
}
