// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use lore_base::runtime::LORE_CONTEXT;
use lore_storage::CorrelationHold;
use lore_storage::ImmutableStore;
use lore_storage::MutableStore;
use lore_telemetry::user_agent_filter::UserAgentFilter;
use lore_transport::quic::QuicOpCode;
use lore_transport::quic::QuicServiceError;
use lore_transport::quic::UnknownCommand;
use lore_transport::quic::command_header::COMMAND_HEADER_SIZE_V4;
use lore_transport::quic::command_header::CommandHeader;
use lore_transport::quic::storage_service::Command;
use lore_transport::quic::storage_service::MAX_CHUNK_SIZE;
use lore_transport::quic::storage_service::command_name;
use tracing::Span;
use tracing::debug;

use crate::auth::jwt::TokenVerification;
use crate::auth::jwt::decode_unsigned_identity;
use crate::authnz::repository_authorizer::Action;
use crate::authnz::repository_authorizer::RepositoryAuthorizer;
use crate::authnz::repository_authorizer::VerifiedToken;
use crate::authnz::repository_authorizer::VerifiedTokenOwned;
use crate::authnz::repository_authorizer::permits_with;
use crate::hooks::HookDispatcher;
use crate::hooks::context::STORAGE_PROTOCOL_LORE_STORAGE;
use crate::protocol::attribute_map::AttributeMap;
use crate::protocol::attribute_map::ConnectionId;
use crate::protocol::client_identify::ClientIdentify;
use crate::protocol::client_identify::ClientUserAgent;
use crate::protocol::storage::authorize::AuthorizeAction;
use crate::protocol::storage::authorize::parse_authorize;
use crate::protocol::storage::connect::TokenVerified;
use crate::protocol::storage::connect::connection_authorized;
use crate::protocol::storage::copy::handle_copy;
use crate::protocol::storage::get::handle_get;
use crate::protocol::storage::messages::LoreResponse;
use crate::protocol::storage::messages::MessageHandleError;
use crate::protocol::storage::messages::MessageParseError;
use crate::protocol::storage::messages::Response;
use crate::protocol::storage::mutable_cas::handle_mutable_cas;
use crate::protocol::storage::mutable_load::handle_mutable_load;
use crate::protocol::storage::mutable_store_handler::handle_mutable_store;
use crate::protocol::storage::put::handle_put;
use crate::protocol::storage::query::handle_query;
use crate::protocol::storage::session::SessionError;
use crate::protocol::storage::session::SessionMap;
use crate::protocol::storage::session::correlation_id_or_new;
use crate::protocol::storage::usage::PutCounts;
use crate::protocol::storage::usage::UsageWindow;
use crate::protocol::storage::usage::UsageWindowIdentity;
use crate::protocol::storage::verify::handle_verify;
use crate::quic::NO_CONNECTION_ID;
use crate::quic::NO_CORRELATION_ID;
use crate::quic::NO_REPOSITORY_ID;
use crate::quic::NO_USER_ID;
use crate::quic::ProtocolErrorInfo;
use crate::quic::QuicErrorStatus;
use crate::quic::QuicService;
use crate::quic::storage_service::ParsedStorageRequest;
use crate::quic::storage_service::build_storage_protocol_request_span;
use crate::quic::storage_service::is_internal_error;
use crate::quic::storage_service::message_handle_error_to_label;
use crate::quic::storage_service::parse_message_for_opcode_v4;
use crate::telemetry::StorageProtocol;
use crate::util::setup_execution;

const RESERVED_OPCODE_PING: QuicOpCode = 4;
const RESERVED_OPCODE_CORRELATE: QuicOpCode = 5;

#[derive(Debug)]
pub enum ParsedStorageRequestV4 {
    AuthorizeStart {
        repository: lore_revision::lore::RepositoryId,
        correlation_id: String,
        auth_token: Vec<u8>,
    },
    AuthorizeStop {
        session_id: u32,
    },
    StorageCommand {
        session_id: u32,
        opcode: QuicOpCode,
        payload: Bytes,
    },
    ClientIdentify(ClientIdentify),
}

fn quic_error_v4(error: &MessageHandleError) -> QuicServiceError {
    match error {
        MessageHandleError::AuthorizationFailure(_) | MessageHandleError::MissingToken => {
            QuicServiceError::NotAuthorized
        }
        MessageHandleError::FragmentNotFound | MessageHandleError::MutableDataNotFound(_) => {
            QuicServiceError::NotFound
        }
        MessageHandleError::SlowDown | MessageHandleError::SessionLimitReached => {
            QuicServiceError::SlowDown
        }
        MessageHandleError::Oversized => QuicServiceError::Oversized,
        _ => QuicServiceError::Failed,
    }
}

/// The user a usage window names for a session's `user_id`: `<unknown>` for a session without
/// an identity, as a gRPC call without a token names its caller.
fn identity_or_unknown(user_id: &str) -> String {
    if user_id.is_empty() {
        crate::util::get_user_id_from_token_ref(None)
    } else {
        user_id.to_owned()
    }
}

/// What a storage command adds to its session's usage window when it succeeds, taken from the
/// request before the handler consumes it.
enum Counted {
    /// A get or a resolved get, counted from the fragment it served.
    Get,
    /// A put or a resolved put that stores a fragment.
    Put(PutCounts),
    Copy,
    /// Anything else, a get of metadata alone among them.
    Nothing,
}

impl Counted {
    fn of(request: &ParsedStorageRequest) -> Self {
        match request {
            ParsedStorageRequest::Get(_) | ParsedStorageRequest::GetResolved(_) => Counted::Get,
            ParsedStorageRequest::Put(put) => {
                Counted::Put(PutCounts::of(put.fragment(), put.payload_len()))
            }
            ParsedStorageRequest::PutResolved(resolved) => match resolved.put() {
                Some(put) => Counted::Put(PutCounts::of(put.fragment(), put.payload_len())),
                None => Counted::Nothing,
            },
            ParsedStorageRequest::Copy(_) => Counted::Copy,
            _ => Counted::Nothing,
        }
    }

    fn record(self, usage: &UsageWindow, response: &LoreResponse) {
        match (self, response) {
            (Counted::Get, LoreResponse::Get(get)) => {
                usage.record_get(&get.fragment, get.payload.len());
            }
            (Counted::Get, LoreResponse::GetResolved(get)) => {
                usage.record_get(&get.fragment, get.payload.len());
            }
            (Counted::Put(put), _) => usage.record_put(put),
            (Counted::Copy, _) => usage.record_copy(),
            _ => {}
        }
    }
}

#[lore_macro::test_pub]
pub struct StorageServiceV4 {
    token_verification: Arc<TokenVerification>,
    repository_authorizer: Arc<dyn RepositoryAuthorizer>,
    immutable_store: Arc<dyn ImmutableStore>,
    local_store: Arc<dyn ImmutableStore>,
    mutable_store: Arc<dyn MutableStore>,
    session_map: Arc<SessionMap>,
    user_agent_filter: Arc<UserAgentFilter>,
    hook_dispatcher: Arc<HookDispatcher>,
}

impl StorageServiceV4 {
    /// A storage service for one connection, holding that connection's sessions in `session_map`
    /// and dispatching their `StorageUsage` hooks through `hook_dispatcher`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        token_verification: Arc<TokenVerification>,
        repository_authorizer: Arc<dyn RepositoryAuthorizer>,
        immutable_store: Arc<dyn ImmutableStore>,
        local_store: Arc<dyn ImmutableStore>,
        mutable_store: Arc<dyn MutableStore>,
        user_agent_filter: Arc<UserAgentFilter>,
        session_map: SessionMap,
        hook_dispatcher: Arc<HookDispatcher>,
    ) -> Self {
        Self {
            token_verification,
            repository_authorizer,
            immutable_store,
            local_store,
            mutable_store,
            session_map: Arc::new(session_map),
            user_agent_filter,
            hook_dispatcher,
        }
    }

    /// What the stores keep for calls under `correlation_id` while a session names it.
    fn hold_correlation(&self, correlation_id: &str) -> Vec<CorrelationHold> {
        [
            self.immutable_store.hold_correlation(correlation_id),
            self.mutable_store.hold_correlation(correlation_id),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

#[async_trait]
impl QuicService for StorageServiceV4 {
    type ParsedRequestType = ParsedStorageRequestV4;
    type RequestParseErrorType = MessageParseError;
    type RequestHandlerError = MessageHandleError;

    fn get_service_name_label(&self) -> &'static str {
        StorageProtocol::StorageV4.as_str()
    }

    fn parse_request_bytes(
        &self,
        header: &CommandHeader,
        bytes: Bytes,
    ) -> Result<Self::ParsedRequestType, Self::RequestParseErrorType> {
        let opcode = header.cmd;
        let session_id = header.session_id;

        if opcode == RESERVED_OPCODE_PING || opcode == RESERVED_OPCODE_CORRELATE {
            return Err(MessageParseError::UnknownOpcode(opcode));
        }

        if opcode == Command::ClientIdentify as u8 {
            return Ok(ParsedStorageRequestV4::ClientIdentify(
                ClientIdentify::parse(bytes, false)?,
            ));
        }

        if opcode == Command::Authorize as u8 {
            let action = parse_authorize(session_id, bytes)?;
            return match action {
                AuthorizeAction::Start(start) => Ok(ParsedStorageRequestV4::AuthorizeStart {
                    repository: start.repository,
                    correlation_id: start.correlation_id,
                    auth_token: start.auth_token,
                }),
                AuthorizeAction::Stop(stop) => Ok(ParsedStorageRequestV4::AuthorizeStop {
                    session_id: stop.session_id,
                }),
            };
        }

        // Validate this is a known storage opcode (but don't parse yet — we need session context)
        let _command: Command = opcode
            .try_into()
            .map_err(|_err| MessageParseError::UnknownOpcode(opcode))?;

        Ok(ParsedStorageRequestV4::StorageCommand {
            session_id,
            opcode,
            payload: bytes,
        })
    }

    async fn run_request_handler(
        &self,
        context: Arc<AttributeMap>,
        request: Self::ParsedRequestType,
    ) -> Result<Vec<Bytes>, Self::RequestHandlerError> {
        match request {
            ParsedStorageRequestV4::ClientIdentify(msg) => {
                msg.apply(&context, &self.user_agent_filter);
                Ok(vec![])
            }
            ParsedStorageRequestV4::AuthorizeStart {
                repository,
                correlation_id,
                auth_token,
            } => {
                let mut user_id = String::new();
                let grants;
                let mut token = None;

                if let Some(jwt_verifier) = self.token_verification.verifier() {
                    let token_str = String::from_utf8(auth_token).map_err(|err| {
                        MessageHandleError::AuthorizationFailure(format!(
                            "invalid token encoding: {err}"
                        ))
                    })?;

                    if token_str.is_empty() {
                        return Err(MessageHandleError::MissingToken);
                    }

                    let authorization = jwt_verifier
                        .verify_token(&token_str)
                        .await
                        .map_err(|err| MessageHandleError::AuthorizationFailure(err.to_string()))?;

                    let verified = VerifiedToken {
                        raw: &token_str,
                        claims: &authorization,
                    };
                    grants = self
                        .repository_authorizer
                        .granted_access(Some(&verified), repository)
                        .await
                        .map_err(MessageHandleError::from_authorization)?;
                    token = Some(Arc::new(verified.owned()));
                    context.insert(TokenVerified);

                    user_id = crate::util::get_user_id_from_token(Some(authorization));
                } else {
                    if let TokenVerification::TrustUnsigned = *self.token_verification
                        && !auth_token.is_empty()
                    {
                        let claims = std::str::from_utf8(&auth_token)
                            .map_err(|err| err.to_string())
                            .and_then(|token| {
                                decode_unsigned_identity(token).map_err(|err| err.to_string())
                            })
                            .map_err(MessageHandleError::AuthorizationFailure)?;
                        user_id = claims.identity().to_string();
                    }
                    // Enumerated without a token too, so each command is a set
                    // lookup rather than an authorizer call.
                    grants = self
                        .repository_authorizer
                        .granted_access(None, repository)
                        .await
                        .map_err(MessageHandleError::from_authorization)?;
                }

                let session_map = self.session_map.clone();
                // A session that names no correlation id gets its own before the holds, so its
                // calls run under what the stores keep for it.
                let correlation_id = correlation_id_or_new(correlation_id);
                let held = self.hold_correlation(&correlation_id);
                let usage = UsageWindow::open(&self.hook_dispatcher, || UsageWindowIdentity {
                    repository,
                    user: identity_or_unknown(&user_id),
                    user_agent: context
                        .get::<ClientUserAgent>()
                        .and_then(|agent| agent.0.clone()),
                    correlation_id: correlation_id.clone(),
                    protocol: STORAGE_PROTOCOL_LORE_STORAGE,
                });
                match session_map.start(
                    repository,
                    correlation_id,
                    user_id,
                    grants,
                    token,
                    held,
                    usage,
                ) {
                    Ok((session_id, correlation_id)) => {
                        debug!(
                            session_id,
                            repository = %repository,
                            correlation_id,
                            "Authorized session"
                        );
                        let response_data = vec![Bytes::copy_from_slice(&session_id.to_le_bytes())];
                        Ok(response_data)
                    }
                    Err(SessionError::LimitReached) => Err(MessageHandleError::SessionLimitReached),
                    Err(SessionError::CounterExhausted | SessionError::NotFound) => {
                        Err(MessageHandleError::InternalError)
                    }
                }
            }
            ParsedStorageRequestV4::AuthorizeStop { session_id } => {
                let session_map = self.session_map.clone();
                match session_map.stop(session_id) {
                    Ok(()) => {
                        debug!(session_id, "Session stopped");
                        Ok(vec![])
                    }
                    Err(SessionError::NotFound) => Err(MessageHandleError::NotConnected),
                    Err(_) => Err(MessageHandleError::InternalError),
                }
            }
            ParsedStorageRequestV4::StorageCommand {
                session_id,
                opcode,
                payload,
            } => {
                // Parse the storage command payload using v4-aware parsers — Copy carries an
                // extra `target_context` field on the wire that the legacy parser cannot decode.
                let parsed = parse_message_for_opcode_v4(opcode, payload).map_err(|err| {
                    tracing::warn!("Failed to parse v4 storage command: {err}");
                    MessageHandleError::InternalError
                })?;

                let session_map = self.session_map.clone();
                let session = session_map
                    .get(session_id)
                    .ok_or(MessageHandleError::NotConnected)?;

                let repository = session.repository;
                let correlation_id = session.correlation_id.clone();
                let user_id = session.user_id.clone();
                let token = session.token.clone();
                let authorized_sources = session.authorized_sources.clone();
                let usage = session.usage.as_ref().map(|open| open.window().clone());

                // Answered from the session's grants while they are borrowed, so
                // the per-command check copies nothing. `Some(None)`: the
                // authorizer could not enumerate, so it is asked below.
                let action = parsed.required_action();
                let enumerated = action
                    .map(|action| session.grants.as_ref().map(|grants| grants.permits(action)));
                drop(session);
                let permitted = match (action, enumerated) {
                    (Some(action), Some(None)) => {
                        let verified = token.as_deref().map(VerifiedTokenOwned::as_token);
                        permits_with(
                            self.repository_authorizer.as_ref(),
                            None,
                            verified.as_ref(),
                            repository,
                            action,
                        )
                        .await
                        .map_err(MessageHandleError::from_authorization)?
                    }
                    (_, Some(Some(permitted))) => permitted,
                    _ => true,
                };
                if !permitted {
                    return Err(MessageHandleError::AuthorizationFailure(
                        "Action not permitted".to_string(),
                    ));
                }

                let counted = usage.as_ref().map(|_| Counted::of(&parsed));

                // Dispatch to standalone handler functions with explicit session context
                let response = match parsed {
                    crate::quic::storage_service::ParsedStorageRequest::Get(get) => {
                        handle_get(
                            get.address,
                            repository,
                            correlation_id,
                            user_id,
                            self.immutable_store.clone(),
                        )
                        .await
                    }
                    crate::quic::storage_service::ParsedStorageRequest::GetMetadata(get) => {
                        crate::protocol::storage::get::handle_get_metadata(
                            get.address,
                            repository,
                            correlation_id,
                            user_id,
                            self.immutable_store.clone(),
                        )
                        .await
                    }
                    crate::quic::storage_service::ParsedStorageRequest::Put(put) => {
                        handle_put(
                            &put,
                            repository,
                            correlation_id,
                            user_id,
                            self.immutable_store.clone(),
                        )
                        .await
                    }
                    crate::quic::storage_service::ParsedStorageRequest::Query(query) => {
                        LORE_CONTEXT
                            .scope(
                                setup_execution(module_path!(), correlation_id, user_id),
                                handle_query(
                                    &query.address,
                                    repository,
                                    self.immutable_store.clone(),
                                ),
                            )
                            .await
                    }
                    crate::quic::storage_service::ParsedStorageRequest::Verify(verify) => {
                        handle_verify(
                            verify.address,
                            verify.heal,
                            repository,
                            correlation_id,
                            user_id,
                            self.local_store.clone(),
                            self.immutable_store.clone(),
                        )
                        .await
                    }
                    crate::quic::storage_service::ParsedStorageRequest::Copy(copy) => {
                        // The destination was checked at this session's start;
                        // a cross-partition source is this command's own
                        // question, asked with this session's token — another
                        // session's authorization on the connection must not
                        // vouch for it. A source this session's token already
                        // cleared is remembered, so a repeated copy from it
                        // skips the check.
                        if copy.source_repository != repository
                            && !authorized_sources.contains(&copy.source_repository)
                        {
                            let verified = token.as_deref().map(VerifiedTokenOwned::as_token);
                            self.repository_authorizer
                                .check_repository_access(
                                    verified.as_ref(),
                                    copy.source_repository,
                                    Action::Read,
                                )
                                .await
                                .map_err(MessageHandleError::from_authorization)?;
                            authorized_sources.insert(copy.source_repository);
                        }
                        handle_copy(
                            copy.source_repository,
                            copy.source_address,
                            repository,
                            copy.target_context,
                            correlation_id,
                            user_id,
                            self.immutable_store.clone(),
                        )
                        .await
                    }
                    crate::quic::storage_service::ParsedStorageRequest::MutableLoad(load) => {
                        handle_mutable_load(
                            load.key,
                            load.key_type,
                            repository,
                            correlation_id,
                            user_id,
                            self.mutable_store.clone(),
                        )
                        .await
                    }
                    crate::quic::storage_service::ParsedStorageRequest::GetResolved(resolved) => {
                        crate::protocol::storage::get_resolved::handle_get_resolved(
                            resolved.key,
                            resolved.context,
                            resolved.flags,
                            repository,
                            correlation_id,
                            user_id,
                            self.mutable_store.clone(),
                            self.immutable_store.clone(),
                        )
                        .await
                    }
                    crate::quic::storage_service::ParsedStorageRequest::PutResolved(resolved) => {
                        crate::protocol::storage::put_resolved::handle_put_resolved(
                            resolved.key,
                            resolved.put(),
                            resolved.address,
                            repository,
                            correlation_id,
                            user_id,
                            self.mutable_store.clone(),
                            self.immutable_store.clone(),
                        )
                        .await
                    }
                    crate::quic::storage_service::ParsedStorageRequest::MutableStoreOp(store) => {
                        handle_mutable_store(
                            store.key,
                            store.value,
                            store.key_type,
                            repository,
                            correlation_id,
                            user_id,
                            self.mutable_store.clone(),
                        )
                        .await
                    }
                    crate::quic::storage_service::ParsedStorageRequest::MutableCas(cas) => {
                        handle_mutable_cas(
                            cas.key,
                            cas.expected,
                            cas.value,
                            cas.key_type,
                            repository,
                            correlation_id,
                            user_id,
                            self.mutable_store.clone(),
                        )
                        .await
                    }
                    // Connect and Correlate are v2-only, handled as reserved opcodes above
                    crate::quic::storage_service::ParsedStorageRequest::Connect(_)
                    | crate::quic::storage_service::ParsedStorageRequest::Correlate(_) => {
                        Err(MessageHandleError::NotImplemented)
                    }
                }?;

                if let (Some(usage), Some(counted)) = (usage, counted) {
                    counted.record(&usage, &response);
                }
                Ok(response.data())
            }
        }
    }

    fn command_to_metrics_label(&self, opcode: QuicOpCode) -> &'static str {
        if opcode == RESERVED_OPCODE_PING || opcode == RESERVED_OPCODE_CORRELATE {
            return "reserved";
        }
        if opcode == Command::Authorize as u8 {
            return "authorize";
        }
        let command: Result<Command, UnknownCommand> = opcode.try_into();
        match command {
            Ok(command) => command_name(&command),
            Err(_) => "unknown",
        }
    }

    fn transform_protocol_error(&self, error: &Self::RequestHandlerError) -> ProtocolErrorInfo {
        let service_error = quic_error_v4(error);
        let is_appropriate_for_logging = !matches!(
            service_error,
            QuicServiceError::SlowDown | QuicServiceError::NotFound
        );

        ProtocolErrorInfo {
            response_error_code: service_error as QuicErrorStatus,
            message_handle_label: message_handle_error_to_label(error),
            is_internal_error: is_internal_error(error),
            is_appropriate_for_logging,
        }
    }

    fn max_chunk_size(&self) -> usize {
        MAX_CHUNK_SIZE
    }

    fn header_size(&self) -> usize {
        COMMAND_HEADER_SIZE_V4
    }

    fn connection_authorized(&self, context: &AttributeMap) -> bool {
        connection_authorized(&self.token_verification, context)
    }

    fn build_request_span(
        &self,
        header: &CommandHeader,
        _message: &Self::ParsedRequestType,
        context: &Arc<AttributeMap>,
    ) -> Span {
        let connection_id = context
            .get::<ConnectionId>()
            .map_or_else(|| NO_CONNECTION_ID.to_string(), |id| id.0.to_string());

        let session = if header.session_id != 0 {
            self.session_map.get(header.session_id)
        } else {
            None
        };

        let (repository_id, correlation_id, user_id) = match session {
            Some(session) => {
                let repository_id = session.repository.to_string();
                let repository_id = if repository_id.is_empty() {
                    NO_REPOSITORY_ID.to_string()
                } else {
                    repository_id
                };
                let correlation_id = if session.correlation_id.is_empty() {
                    NO_CORRELATION_ID.to_string()
                } else {
                    session.correlation_id.clone()
                };
                let user_id = if session.user_id.is_empty() {
                    NO_USER_ID.to_string()
                } else {
                    session.user_id.clone()
                };
                (repository_id, correlation_id, user_id)
            }
            None => (
                NO_REPOSITORY_ID.to_string(),
                NO_CORRELATION_ID.to_string(),
                NO_USER_ID.to_string(),
            ),
        };

        let user_agent = context.get::<crate::protocol::client_identify::UserAgentValue>();
        build_storage_protocol_request_span(
            header.cmd,
            StorageProtocol::StorageV4,
            &connection_id,
            &repository_id,
            &correlation_id,
            &user_id,
            user_agent
                .as_ref()
                .map_or(crate::quic::NO_USER_AGENT, |v| v.0.as_ref()),
        )
    }
}
