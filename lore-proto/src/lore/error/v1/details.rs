// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The `google.rpc.ErrorInfo` a Lore service attaches to a refusal, as gRPC carries it in a
//! status's details, encoded as a `google.rpc.Status` whose details pack it in a
//! `google.protobuf.Any`.

use std::collections::HashMap;

use prost::Message;

use super::ErrorReason;

/// The domain of the `google.rpc.ErrorInfo` a Lore service attaches to a refusal.
pub const LORE_ERROR_DOMAIN: &str = "lore.error.v1";

/// The type URL of a `google.rpc.ErrorInfo` packed in a `google.protobuf.Any`.
pub const ERROR_INFO_TYPE_URL: &str = "type.googleapis.com/google.rpc.ErrorInfo";

/// `google.rpc.ErrorInfo`: why a service refused a call, and what about the call it refused.
#[derive(Clone, PartialEq, prost::Message)]
pub struct ErrorInfo {
    /// The reason, a value of an enum of the domain's, by name.
    #[prost(string, tag = "1")]
    pub reason: String,
    /// The domain that defines `reason`.
    #[prost(string, tag = "2")]
    pub domain: String,
    /// What the refusal is about, by key, as the domain documents it for `reason`.
    #[prost(map = "string, string", tag = "3")]
    pub metadata: HashMap<String, String>,
}

/// `google.rpc.Status`, as gRPC carries it in a status's details, with only `details`: decoding
/// skips `code` and `message`, which repeat the status's own.
#[derive(Clone, PartialEq, prost::Message)]
pub struct RpcStatus {
    #[prost(message, repeated, tag = "3")]
    pub details: Vec<RpcAny>,
}

/// `google.protobuf.Any`: a message of the type `type_url` names, encoded.
#[derive(Clone, PartialEq, prost::Message)]
pub struct RpcAny {
    #[prost(string, tag = "1")]
    pub type_url: String,
    #[prost(bytes = "vec", tag = "2")]
    pub value: Vec<u8>,
}

/// The `ErrorReason` of the `google.rpc.ErrorInfo` in the details of `status`, with that
/// `ErrorInfo`, where the first `ErrorInfo` that decodes is of the Lore domain and names a known
/// reason. A status that carries no details costs no decoding.
pub fn lore_error_info(status: &tonic::Status) -> Option<(ErrorReason, ErrorInfo)> {
    if status.details().is_empty() {
        return None;
    }
    let details = RpcStatus::decode(status.details()).ok()?;
    let info = details
        .details
        .iter()
        .filter(|any| any.type_url == ERROR_INFO_TYPE_URL)
        .find_map(|any| ErrorInfo::decode(any.value.as_slice()).ok())?;
    if info.domain != LORE_ERROR_DOMAIN {
        return None;
    }
    let reason = ErrorReason::from_str_name(&info.reason)?;
    Some((reason, info))
}

/// The details of a status that carry `info` alone, as [`lore_error_info`] reads them: a
/// `google.rpc.Status` with only its details, without the copy of the status's code and message.
pub fn error_info_details(info: &ErrorInfo) -> Vec<u8> {
    RpcStatus {
        details: vec![RpcAny {
            type_url: ERROR_INFO_TYPE_URL.to_owned(),
            value: info.encode_to_vec(),
        }],
    }
    .encode_to_vec()
}
