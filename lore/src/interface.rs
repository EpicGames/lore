// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::ffi::CString;
use std::path::PathBuf;
use std::sync::LazyLock;

use lore_base::error::CallsStillRunning;
use lore_base::error::ShutDown;
use lore_base::error::ShutDownInCallback;
use lore_error_set::FfiError;

pub type LoreEvent = lore_revision::interface::LoreEvent;

/// Return the tag identifying the type of an event.
#[unsafe(no_mangle)]
pub extern "C" fn lore_event_type(event: &LoreEvent) -> u32 {
    event.discriminant()
}

pub type LoreLogConfig = crate::log::LoreLogConfig;
pub type LoreGlobalArgs = lore_revision::interface::LoreGlobalArgs;
pub type LoreEventCallback = lore_revision::interface::LoreEventCallback;
pub type LoreEventCallbackConfig = lore_revision::interface::LoreEventCallbackConfig;
pub type LoreMetadata = lore_revision::interface::LoreMetadata;
pub type LoreMetadataType = lore_revision::interface::LoreMetadataType;
pub type LoreNodeType = lore_revision::interface::LoreNodeType;
pub type LoreFileAction = lore_revision::interface::LoreFileAction;
pub type LoreLogLevel = lore_base::log::LoreLogLevel;
pub type LoreBranchLocation = lore_revision::interface::LoreBranchLocation;

pub type Context = lore_storage::Context;
pub type Partition = lore_storage::Partition;
pub type Hash = lore_storage::Hash;
pub type Fragment = lore_storage::Fragment;
pub type FragmentFlags = lore_storage::FragmentFlags;
pub use lore_base::error::NotAuthenticated;
pub use lore_base::error::NotAuthorized;
pub use lore_base::types::FRAGMENT_SIZE_THRESHOLD;
pub type LoreString = lore_revision::interface::LoreString;
pub type LoreArray<T> = lore_revision::interface::LoreArray<T>;

/// Named by `lore_repository_create_args_t::use_shared_store`; re-exported so callers need no
/// dependency on `lore_revision`.
pub use lore_revision::auth::AuthMode;
pub use lore_revision::auth::AuthPath;
pub use lore_revision::auth::UnknownAuthMode;
pub use lore_revision::file::unmergeable::LoreUnmergeableDecision;
pub use lore_revision::file::unmergeable::LoreUnmergeableSource;
pub use lore_revision::filter::FilterReason;
pub use lore_revision::instance::LoreRepositoryInstanceCloneMethod;
pub use lore_revision::instance::LoreRepositoryInstanceClonePhase;
pub use lore_revision::instance::LoreRepositoryInstanceMountState;
pub use lore_revision::instance::LoreRepositoryInstanceVfs;
pub use lore_revision::repository::LoreSharedStoreMode;

use crate::call_delegation::dispatch_command;
use crate::call_delegation::invoke_locally;
use crate::call_delegation::run_asynchronously;
use crate::call_delegation::run_command;
use crate::call_delegation::run_command_locally;
use crate::call_delegation::run_synchronously;
use crate::cancel::LoreCancelToken;
use crate::log;

pub type LoreLogEventData = lore_revision::event::LoreLogEventData;
pub type LoreMetadataEventData = lore_revision::event::LoreMetadataEventData;
pub type LoreAuthUserInfoEventData = lore_revision::auth::userinfo::LoreAuthUserInfoEventData;

pub type LoreFileStageProgressEventData = lore_revision::stage::LoreFileStageProgressEventData;
pub type LoreFileStageCountData = lore_revision::stage::LoreFileStageCountData;
pub type LoreFileResetProgressEventData =
    lore_revision::file::reset::LoreFileResetProgressEventData;
pub type LoreFileResetCountData = lore_revision::file::reset::LoreFileResetCountData;
pub type LoreFileUnstageCountData = lore_revision::file::unstage::LoreFileUnstageCountData;
pub type LoreFileAuditEventData = lore_revision::file::audit::LoreFileAuditEventData;
pub type LoreScopeEventData = lore_revision::scope::remote::LoreScopeEventData;
pub type LoreScopeLiveLatestEventData = lore_revision::scope::remote::LoreScopeLiveLatestEventData;
pub type LoreBranchScopeEventData = lore_revision::branch::scope_report::LoreBranchScopeEventData;
pub type LoreFileAuditOutcome = lore_revision::file::audit::LoreFileAuditOutcome;
pub type LorePathIgnoreEventData = lore_revision::path::LorePathIgnoreEventData;
pub type LoreRevisionHistoryEntryEventData =
    lore_revision::revision::history::LoreRevisionHistoryEntryEventData;
pub type LoreRevisionInfoEventData = lore_revision::revision::info::LoreRevisionInfoEventData;
pub type LoreRevisionInfoDeltaEventData =
    lore_revision::revision::info::LoreRevisionInfoDeltaEventData;
pub type LoreRevisionCommitRevisionEventData =
    lore_revision::commit::LoreRevisionCommitRevisionEventData;
pub type LoreRevisionCommitStatsEventData = lore_revision::commit::LoreRevisionCommitStatsEventData;
pub type LoreCommitFileStatsData = lore_revision::commit::LoreCommitFileStatsData;
pub type LoreBranchPushStatsEventData = lore_revision::branch::push::LoreBranchPushStatsEventData;
pub type LoreFragmentStatsData = lore_storage::FragmentWriteCounts;
pub type LoreRevisionSyncProgressEventData =
    lore_revision::revision::sync::LoreRevisionSyncProgressEventData;
pub type LoreRevisionSyncFileEventData =
    lore_revision::revision::sync::LoreRevisionSyncFileEventData;
pub type LoreRevisionSyncRevisionEventData =
    lore_revision::revision::sync::LoreRevisionSyncRevisionEventData;
pub type LoreRevisionBisectEventData = lore_revision::revision::bisect::LoreRevisionBisectEventData;
pub type LoreRevisionResolveEventData = lore_revision::revision::LoreRevisionResolveEventData;
pub type LoreRevisionResolveTarget = lore_revision::revision::LoreRevisionResolveTarget;
pub type LoreLinkChangeEventData = lore_revision::link::LoreLinkChangeEventData;
pub type LoreLinkEntryEventData = lore_revision::event::LoreLinkEntryEventData;
pub type LoreLinkBranchCreateEventData = lore_revision::link::LoreLinkBranchCreateEventData;
pub type LoreFragmentWriteEventData = lore_revision::immutable::LoreFragmentWriteEventData;
pub type LoreCompleteEventData = lore_revision::event::LoreCompleteEventData;
pub type LoreMaintenanceEventData = lore_revision::event::LoreMaintenanceEventData;
pub type LoreServiceStatusEventData = lore_revision::event::LoreServiceStatusEventData;
pub type LoreServiceMessageEventData = lore_revision::event::LoreServiceMessageEventData;
pub type LoreExternalRootState = lore_revision::event::LoreExternalRootState;

pub mod metadata {
    pub const MESSAGE: &str = lore_revision::metadata::MESSAGE;
    pub const TIMESTAMP: &str = lore_revision::metadata::TIMESTAMP;
    pub const CREATED_BY: &str = lore_revision::metadata::CREATED_BY;
    pub const COMMITTED_BY: &str = lore_revision::metadata::COMMITTED_BY;
    pub const REVIEWED_BY: &str = lore_revision::metadata::REVIEWED_BY;
    pub const MERGED_BY: &str = lore_revision::metadata::MERGED_BY;
    pub const BRANCH: &str = lore_revision::metadata::BRANCH;
    pub const P4_CHANGELIST: &str = lore_revision::metadata::P4_CHANGELIST;
    pub const RESTORED_FROM: &str = lore_revision::metadata::RESTORED_FROM;
    pub const REVERTED_FROM: &str = lore_revision::metadata::REVERTED_FROM;
}

pub type LoreAuthUserInfoArgs = crate::auth::LoreAuthUserInfoArgs;

/// Resolve user IDs to display names using the remote authentication service.
/// Requires an authenticated connection.
///
/// This call does not take a cancel yet.
///
/// The user directory may be asked in several requests. The call fails only
/// when every request fails; otherwise a user ID whose request failed gets no
/// event. The `LORE_EVENT_AUTH_USER_INFO` events delivered before a failure
/// are valid.
///
/// When no user IDs are provided, returns the current user's identity using
/// locally cached tokens (equivalent to `lore_auth_local_user_info`).
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Auth Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_AUTH_USER_INFO` | `lore_auth_user_info_event_data_t` | Emitted with user id and display name for each resolved user |
#[unsafe(no_mangle)]
pub extern "C" fn lore_auth_user_info(
    globals: &LoreGlobalArgs,
    args: &LoreAuthUserInfoArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_auth_user_info`.
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_auth_user_info_async(
    globals: &LoreGlobalArgs,
    args: &LoreAuthUserInfoArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreAuthLoginWithTokenArgs = crate::auth::LoreAuthLoginWithTokenArgs;

/// Authenticate using an existing bearer token, or, when `client_id` is set, as the
/// registered client it names with `client_secret`.
///
/// This call does not take a cancel.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Auth Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_AUTH_USER_INFO` | `lore_auth_user_info_event_data_t` | Emitted with user id and display name after successful token authentication |
#[unsafe(no_mangle)]
pub extern "C" fn lore_auth_login_with_token(
    globals: &LoreGlobalArgs,
    args: &LoreAuthLoginWithTokenArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_auth_login_with_token`.
///
/// This call does not take a cancel.
#[unsafe(no_mangle)]
pub extern "C" fn lore_auth_login_with_token_async(
    globals: &LoreGlobalArgs,
    args: &LoreAuthLoginWithTokenArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreAuthListArgs = crate::auth::LoreAuthListArgs;

/// List all stored authentication identities.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Auth Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_AUTH_IDENTITY` | `lore_auth_identity_event_data_t` | Emitted once per stored identity |
#[unsafe(no_mangle)]
pub extern "C" fn lore_auth_list(
    globals: &LoreGlobalArgs,
    args: &LoreAuthListArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_auth_list`.
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_auth_list_async(
    globals: &LoreGlobalArgs,
    args: &LoreAuthListArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreAuthLogoutArgs = crate::auth::LoreAuthLogoutArgs;

/// Remove stored authentication and authorization tokens.
///
/// This call does not take a cancel.
///
/// Each login removed with its refresh token is then revoked if the auth service offers
/// revocation. A failed revocation fails the call after the tokens are removed, so a non-zero
/// return value or `LORE_EVENT_COMPLETE` status does not mean the tokens are still stored.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_auth_logout(
    globals: &LoreGlobalArgs,
    args: &LoreAuthLogoutArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_auth_logout`.
///
/// This call does not take a cancel.
#[unsafe(no_mangle)]
pub extern "C" fn lore_auth_logout_async(
    globals: &LoreGlobalArgs,
    args: &LoreAuthLogoutArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreAuthClearArgs = crate::auth::LoreAuthClearArgs;

/// Clear all stored authentication data.
///
/// This call does not take a cancel.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_auth_clear(
    globals: &LoreGlobalArgs,
    args: &LoreAuthClearArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_auth_clear`.
///
/// This call does not take a cancel.
#[unsafe(no_mangle)]
pub extern "C" fn lore_auth_clear_async(
    globals: &LoreGlobalArgs,
    args: &LoreAuthClearArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreAuthLocalUserInfoArgs = crate::auth::LoreAuthLocalUserInfoArgs;

/// Resolve user identities to display names from locally stored JWT tokens.
///
/// This call does not take a cancel yet.
///
/// Decodes cached JWT tokens to extract display names. For user IDs without a
/// local token, returns the raw user ID. For remote resolution with proper
/// authorization, use `lore_auth_user_info` which queries the remote
/// authentication service.
///
/// When `user_ids` is empty, the call resolves the current user:
/// `globals.identity`, else the identity the repository's config records, else
/// the first identity stored for the auth endpoint.
///
/// When `auth_endpoint` is empty, the call reads it from the repository's
/// remote, and first refreshes an expired stored token unless the call
/// supplies a token. The refresh contacts the auth service and replaces the
/// stored tokens; a refused or failed refresh removes the stored refresh token.
///
/// Every identity is answered with an `AUTH_USER_INFO` event, and an identity
/// with a locally stored token also with an `AUTH_USER_TOKEN` event. Its
/// `token` holds the cached identity token when `with_identity_token` is set,
/// and is empty otherwise.
///
/// With `globals.offline` set, or `globals.local` set and neither
/// `with_access_token` nor `with_claims`, and an empty `auth_endpoint`, the
/// identities resolve without connecting and no token is refreshed, from the
/// stored logins whose token the domain of the repository's remote accepts. A
/// supplied token is used as given. Without `globals.identity` or a recorded
/// identity, the current user is the first such login at each auth URL. Without
/// a supplied token, the call fails with `NotAuthenticated` when the current
/// user has no such login, and a requested identity without one gets no
/// `AUTH_USER_TOKEN` event. With `with_access_token` or `with_claims`, a
/// `globals.offline` call fails with `NoRemote` after resolving the identities
/// as above.
///
/// When `with_access_token` or `with_claims` is set, the call requires a
/// repository and additionally emits one `AUTH_IDENTITY` event for the
/// repository-scoped authorization (access) token of the current user. A
/// valid cached token is reused. Otherwise a token exchange is performed
/// against the auth service. The event's `token` holds the token when
/// `with_access_token` is set, and its `claims` hold the token's claims as a
/// JSON object when `with_claims` is set. Each is empty otherwise. With
/// `with_claims`, the call fails with `NotSupported` when the token is not a
/// JWT.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Auth Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_AUTH_USER_INFO` | `lore_auth_user_info_event_data_t` | Emitted with the resolved user id and display name |
/// | `LORE_EVENT_AUTH_USER_TOKEN` | `lore_auth_user_token_event_data_t` | Emitted before `AUTH_USER_INFO` for an identity with a cached token, with the token details; `token` is empty unless `with_identity_token` is set |
/// | `LORE_EVENT_AUTH_IDENTITY` | `lore_auth_identity_event_data_t` | Emitted when `with_access_token` or `with_claims` is set, with the repository-scoped authorization token and its claims as requested |
#[unsafe(no_mangle)]
pub extern "C" fn lore_auth_local_user_info(
    globals: &LoreGlobalArgs,
    args: &LoreAuthLocalUserInfoArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_auth_local_user_info`.
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_auth_local_user_info_async(
    globals: &LoreGlobalArgs,
    args: &LoreAuthLocalUserInfoArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreAuthLoginInteractiveArgs = crate::auth::LoreAuthLoginInteractiveArgs;

/// Authenticate interactively via a browser-based login flow.
///
/// This call does not take a cancel yet.
///
/// With `reuse_session` set, a stored login whose session is still valid, as
/// `session_valid` in `lore_auth_user_token_event_data_t` reports it, is
/// returned without starting a new login.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Auth Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_AUTH_URL` | `lore_auth_url_event_data_t` | Emitted with the login URL when no_browser mode is requested, and whenever the login has a code the user may need to enter or confirm at that URL, browser or not. `user_code` holds the code, or is empty |
/// | `LORE_EVENT_AUTH_PENDING` | `lore_auth_pending_event_data_t` | Emitted before each wait while the login awaits the user's approval, with the seconds elapsed, the seconds until the next poll, and the seconds left before the session expires. |
/// | `LORE_EVENT_AUTH_USER_INFO` | `lore_auth_user_info_event_data_t` | Emitted with user id and display name after successful interactive authentication, or for the stored login it reuses |
#[unsafe(no_mangle)]
pub extern "C" fn lore_auth_login_interactive(
    globals: &LoreGlobalArgs,
    args: &LoreAuthLoginInteractiveArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_auth_login_interactive`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Auth Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_AUTH_URL` | `lore_auth_url_event_data_t` | Emitted with the login URL when no_browser mode is requested, and whenever the login has a code the user may need to enter or confirm at that URL, browser or not. `user_code` holds the code, or is empty |
/// | `LORE_EVENT_AUTH_PENDING` | `lore_auth_pending_event_data_t` | Emitted before each wait while the login awaits the user's approval, with the seconds elapsed, the seconds until the next poll, and the seconds left before the session expires. |
/// | `LORE_EVENT_AUTH_USER_INFO` | `lore_auth_user_info_event_data_t` | Emitted with user id and display name after successful interactive authentication, or for the stored login it reuses |
#[unsafe(no_mangle)]
pub extern "C" fn lore_auth_login_interactive_async(
    globals: &LoreGlobalArgs,
    args: &LoreAuthLoginInteractiveArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreBranchCreateArgs = crate::branch::LoreBranchCreateArgs;

/// Create a new branch in the repository, in the scope `scope` names by ID or by name, or without
/// one in the scope it inherits from its parent. Naming a scope asks the remote for it, and a scope
/// the remote doesn't hold, or an archived one, fails before the branch is created. A create whose
/// `id` names an archived branch restores it in the scope `scope` names, and without one the branch
/// keeps its scope.
///
/// The call also creates the branch in each linked repository, except those linked with
/// `disable_branching` set and those that refuse the caller. Where the pins to start it at there
/// diverged, the remote lacks the revision it would start at or, as far as the local store knows,
/// one below it, or the branch couldn't hold an uncommitted change below a link, it completes with
/// `LORE_ERROR_CODE_INVALID_ARGUMENTS` and creates no branch. The branch is created in the layers
/// last: where that fails, the repository already has the branch, and a forced call has replaced
/// the old one.
///
/// Where the call finds a branch with the name, it fails with
/// `LORE_ERROR_CODE_BRANCH_ALREADY_EXISTS`, unless the global `force` argument is set. It then
/// checks the linked repositories as above, but not those of layers, before it archives anything.
/// It archives the branch with the name, in the local store and, where it can, on the remote, and
/// creates the new one. Where the archive fails and the name is still taken, the call creates no
/// branch and completes with the code of the archive's failure, the local store's where both
/// failed: `LORE_ERROR_CODE_DELETE_PROTECTED` for a protected branch,
/// `LORE_ERROR_CODE_DELETE_DEFAULT` for the default branch, `LORE_ERROR_CODE_DELETE_CURRENT` for
/// the current one, or the code the local store or the remote failed with, such as
/// `LORE_ERROR_CODE_NOT_AUTHORIZED`. Where only the remote refuses, because it protects the branch,
/// that code is `LORE_ERROR_CODE_INTERNAL`, with the remote's message. Where the remote's archive
/// fails and the name is free, as where the remote can't be reached, the call creates the branch,
/// and the remote may keep the old one. A forced call can still fail with
/// `LORE_ERROR_CODE_BRANCH_ALREADY_EXISTS`, as where `id` names a live branch of another name, or
/// where no archive failed and another branch took the name meanwhile.
///
/// Where the call carries uncommitted edits to another branch, it logs a warning naming each file
/// with an edit marked dirty or staged whose lock the branch it leaves holds for the caller, with
/// the `lore` command that moves the lock, or, where the branches are in different scopes, the one
/// that locks the file on the branch it comes to, and moves none. It reads those locks from the
/// server, only where an edit was carried, the server serves causal locks and the call is neither
/// offline, local nor a dry run, and completes with its own status where that read fails.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_ARCHIVE` | `lore_branch_archive_event_data_t` | Emitted by a forced create once the local archive succeeds, before the branch is created or the call fails; `local` and `remote` tell where the archive is known to have reached the branch |
/// | `LORE_EVENT_BRANCH_CREATE` | `lore_branch_create_event_data_t` | Emitted when the branch has been successfully created, includes branch name and id |
/// | `LORE_EVENT_BRANCH_SCOPE` | `lore_branch_scope_event_data_t` | Emitted after a create that doesn't restore the branch, with the scope it is created in or inherits, unless the local store fails to read the scope it inherits |
///
/// ## Link Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LINK_BRANCH_CREATE` | `lore_link_branch_create_event_data_t` | Emitted once per linked repository mount, reporting whether its branch was created or an existing one reused |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_create(
    globals: &LoreGlobalArgs,
    args: &LoreBranchCreateArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_branch_create`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_ARCHIVE` | `lore_branch_archive_event_data_t` | Emitted by a forced create once the local archive succeeds, before the branch is created or the call fails; `local` and `remote` tell where the archive is known to have reached the branch |
/// | `LORE_EVENT_BRANCH_CREATE` | `lore_branch_create_event_data_t` | Emitted when the branch has been successfully created, includes branch name and id |
/// | `LORE_EVENT_BRANCH_SCOPE` | `lore_branch_scope_event_data_t` | Emitted after a create that doesn't restore the branch, with the scope it is created in or inherits, unless the local store fails to read the scope it inherits |
///
/// ## Link Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LINK_BRANCH_CREATE` | `lore_link_branch_create_event_data_t` | Emitted once per linked repository mount, reporting whether its branch was created or an existing one reused |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_create_async(
    globals: &LoreGlobalArgs,
    args: &LoreBranchCreateArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreBranchInfoArgs = crate::branch::LoreBranchInfoArgs;

/// Retrieve metadata about a specific branch.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_INFO` | `lore_branch_info_event_data_t` | Emitted with branch metadata (name, id, category, protection status, etc.) |
/// | `LORE_EVENT_BRANCH_SCOPE` | `lore_branch_scope_event_data_t` | Emitted after `BRANCH_INFO`, with the branch's scope, unless the local store fails to read the scope of a branch the remote doesn't hold |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_info(
    globals: &LoreGlobalArgs,
    args: &LoreBranchInfoArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_branch_info`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_INFO` | `lore_branch_info_event_data_t` | Emitted with branch metadata (name, id, category, protection status, etc.) |
/// | `LORE_EVENT_BRANCH_SCOPE` | `lore_branch_scope_event_data_t` | Emitted after `BRANCH_INFO`, with the branch's scope, unless the local store fails to read the scope of a branch the remote doesn't hold |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_info_async(
    globals: &LoreGlobalArgs,
    args: &LoreBranchInfoArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreBranchDiffArgs = crate::branch::LoreBranchDiffArgs;

/// Show the changes and conflicts between two branches.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_DIFF_BEGIN` | `lore_branch_diff_begin_event_data_t` | Emitted before diff results begin streaming. Includes the resolved branch names and revisions being compared |
/// | `LORE_EVENT_BRANCH_DIFF_CHANGE_BEGIN` | `lore_branch_diff_change_begin_event_data_t` | Emitted before the list of changed files begins |
/// | `LORE_EVENT_BRANCH_DIFF_CHANGE` | `lore_branch_diff_change_event_data_t` | Emitted for each changed file between the two branches |
/// | `LORE_EVENT_BRANCH_DIFF_CHANGE_END` | `lore_branch_diff_change_end_event_data_t` | Emitted after all changed files have been reported |
/// | `LORE_EVENT_BRANCH_DIFF_CONFLICT_BEGIN` | `lore_branch_diff_conflict_begin_event_data_t` | Emitted before the list of conflicting files begins |
/// | `LORE_EVENT_BRANCH_DIFF_CONFLICT` | `lore_branch_diff_conflict_event_data_t` | Emitted for each file that has a conflict between the two branches |
/// | `LORE_EVENT_FILE_DIFF` | `lore_file_diff_event_data_t` | Emitted after a file's `LORE_EVENT_BRANCH_DIFF_CHANGE` or `LORE_EVENT_BRANCH_DIFF_CONFLICT` with its patch, when `file_diff` is set and the file has a patch |
/// | `LORE_EVENT_BRANCH_DIFF_CONFLICT_END` | `lore_branch_diff_conflict_end_event_data_t` | Emitted after all conflict files have been reported |
/// | `LORE_EVENT_BRANCH_DIFF_END` | `lore_branch_diff_end_event_data_t` | Emitted after all diff results have been streamed |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_diff(
    globals: &LoreGlobalArgs,
    args: &LoreBranchDiffArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_branch_diff`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_DIFF_BEGIN` | `lore_branch_diff_begin_event_data_t` | Emitted before diff results begin streaming; carries the resolved branch names and revisions being compared |
/// | `LORE_EVENT_BRANCH_DIFF_CHANGE_BEGIN` | `lore_branch_diff_change_begin_event_data_t` | Emitted before the list of changed files begins |
/// | `LORE_EVENT_BRANCH_DIFF_CHANGE` | `lore_branch_diff_change_event_data_t` | Emitted for each changed file between the two branches |
/// | `LORE_EVENT_BRANCH_DIFF_CHANGE_END` | `lore_branch_diff_change_end_event_data_t` | Emitted after all changed files have been reported |
/// | `LORE_EVENT_BRANCH_DIFF_CONFLICT_BEGIN` | `lore_branch_diff_conflict_begin_event_data_t` | Emitted before the list of conflicting files begins |
/// | `LORE_EVENT_BRANCH_DIFF_CONFLICT` | `lore_branch_diff_conflict_event_data_t` | Emitted for each file that has a conflict between the two branches |
/// | `LORE_EVENT_FILE_DIFF` | `lore_file_diff_event_data_t` | Emitted after a file's `LORE_EVENT_BRANCH_DIFF_CHANGE` or `LORE_EVENT_BRANCH_DIFF_CONFLICT` with its patch, when `file_diff` is set and the file has a patch |
/// | `LORE_EVENT_BRANCH_DIFF_CONFLICT_END` | `lore_branch_diff_conflict_end_event_data_t` | Emitted after all conflict files have been reported |
/// | `LORE_EVENT_BRANCH_DIFF_END` | `lore_branch_diff_end_event_data_t` | Emitted after all diff results have been streamed |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_diff_async(
    globals: &LoreGlobalArgs,
    args: &LoreBranchDiffArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreBranchProtectArgs = crate::branch::LoreBranchProtectArgs;

/// Enable write protection on a branch to prevent direct commits.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_PROTECT` | `lore_branch_protect_event_data_t` | Emitted when the branch has been successfully protected |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_protect(
    globals: &LoreGlobalArgs,
    args: &LoreBranchProtectArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_branch_protect`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_PROTECT` | `lore_branch_protect_event_data_t` | Emitted when the branch has been successfully protected |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_protect_async(
    globals: &LoreGlobalArgs,
    args: &LoreBranchProtectArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreBranchUnprotectArgs = crate::branch::LoreBranchUnprotectArgs;

/// Remove write protection from a branch.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_UNPROTECT` | `lore_branch_unprotect_event_data_t` | Emitted when the branch has been successfully unprotected |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_unprotect(
    globals: &LoreGlobalArgs,
    args: &LoreBranchUnprotectArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_branch_unprotect`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_UNPROTECT` | `lore_branch_unprotect_event_data_t` | Emitted when the branch has been successfully unprotected |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_unprotect_async(
    globals: &LoreGlobalArgs,
    args: &LoreBranchUnprotectArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreBranchArchiveArgs = crate::branch::LoreBranchArchiveArgs;

/// Archive a branch in the repository.
///
/// This call does not take a cancel yet.
///
/// The current branch is refused with `LORE_ERROR_CODE_DELETE_CURRENT`. A layer or link that
/// fails to archive the branch is logged as a warning naming its repository, and the call does
/// not fail for it.
///
/// With `dry_run` set in `lore_global_args_t`, the call makes the same checks and archives
/// nothing, locally, on the remote, or in a layer or link. It asks the remote whether it holds the
/// branch, and fails where the remote can't answer, as the archive would, without the event.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_ARCHIVE` | `lore_branch_archive_event_data_t` | Emitted once the local archive succeeds, even where the remote then fails, or on a dry run once the local checks pass and the remote has answered; `local` and `remote` tell where the archive reaches the branch |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_archive(
    globals: &LoreGlobalArgs,
    args: &LoreBranchArchiveArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_branch_archive`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_ARCHIVE` | `lore_branch_archive_event_data_t` | Emitted once the local archive succeeds, even where the remote then fails, or on a dry run once the local checks pass and the remote has answered; `local` and `remote` tell where the archive reaches the branch |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_archive_async(
    globals: &LoreGlobalArgs,
    args: &LoreBranchArchiveArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreBranchListArgs = crate::branch::LoreBranchListArgs;

/// List the local branches of the repository, or the remote's branches when `remote` is set in
/// `lore_global_args_t`. A remote listing ignores `archived` in `lore_branch_list_args_t`, and a
/// remote that can't be reached or listed fails the call.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_LIST_BEGIN` | `lore_branch_list_begin_event_data_t` | Emitted before branch list entries begin streaming |
/// | `LORE_EVENT_BRANCH_LIST_ENTRY` | `lore_branch_list_entry_event_data_t` | Emitted for each listed branch |
/// | `LORE_EVENT_BRANCH_LIST_END` | `lore_branch_list_end_event_data_t` | Emitted after all branch entries have been streamed |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_list(
    globals: &LoreGlobalArgs,
    args: &LoreBranchListArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_branch_list`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_LIST_BEGIN` | `lore_branch_list_begin_event_data_t` | Emitted before branch list entries begin streaming |
/// | `LORE_EVENT_BRANCH_LIST_ENTRY` | `lore_branch_list_entry_event_data_t` | Emitted for each listed branch |
/// | `LORE_EVENT_BRANCH_LIST_END` | `lore_branch_list_end_event_data_t` | Emitted after all branch entries have been streamed |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_list_async(
    globals: &LoreGlobalArgs,
    args: &LoreBranchListArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreBranchMergeAbortArgs = crate::branch::LoreBranchMergeAbortArgs;

/// Abort an in-progress branch merge and restore the pre-merge state.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads of the merge it aborts, in the diff it reverts where it rolls back no link
/// first, and once just before its first write. Stopped there, it writes nothing: the merge stays
/// in progress as it was. The reads in flight finish first, which bounds the time from the cancel
/// to `LORE_EVENT_COMPLETE`. From its first write to the end of the call it takes no cancel: it
/// restores the working tree, the links and the staged changes, which the files and the links the
/// merge changed bound. Events sent before the cancel are still delivered. On a virtual instance
/// the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_MERGE_ABORT_BEGIN` | `lore_branch_merge_abort_begin_event_data_t` | Emitted when aborting a branch merge, includes staged and current revision hashes |
/// | `LORE_EVENT_BRANCH_MERGE_ABORT_END` | `lore_branch_merge_abort_end_event_data_t` | Emitted after the merge abort has been completed |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted during file realization while reverting merge changes |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_merge_abort(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMergeAbortArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_branch_merge_abort`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads of the merge it aborts, in the diff it reverts where it rolls back no link
/// first, and once just before its first write. Stopped there, it writes nothing: the merge stays
/// in progress as it was. The reads in flight finish first, which bounds the time from the cancel
/// to `LORE_EVENT_COMPLETE`. From its first write to the end of the call it takes no cancel: it
/// restores the working tree, the links and the staged changes, which the files and the links the
/// merge changed bound. Events sent before the cancel are still delivered. On a virtual instance
/// the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_MERGE_ABORT_BEGIN` | `lore_branch_merge_abort_begin_event_data_t` | Emitted when aborting a branch merge, includes staged and current revision hashes |
/// | `LORE_EVENT_BRANCH_MERGE_ABORT_END` | `lore_branch_merge_abort_end_event_data_t` | Emitted after the merge abort has been completed |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted during file realization while reverting merge changes |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_merge_abort_async(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMergeAbortArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreBranchMergeConflictsListArgs = crate::branch::LoreBranchMergeConflictsListArgs;
pub type LoreBranchMergeLinkPinConflictEventData =
    lore_revision::branch::merge::LoreBranchMergeLinkPinConflictEventData;
pub type LoreBranchMergeLinkPinResolvedEventData =
    lore_revision::branch::merge::LoreBranchMergeLinkPinResolvedEventData;
pub type LoreLinkPinResolution = lore_revision::branch::merge::LoreLinkPinResolution;

/// List every conflict the open merge still holds, files and link rows alike.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_MERGE_CONFLICT_FILE` | `lore_branch_merge_conflict_file_event_data_t` | Emitted for each file still in conflict |
/// | `LORE_EVENT_BRANCH_MERGE_LINK_PIN_CONFLICT` | `lore_branch_merge_link_pin_conflict_event_data_t` | Emitted for each link row still awaiting a side |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_merge_conflicts_list(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMergeConflictsListArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_branch_merge_conflicts_list`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_MERGE_CONFLICT_FILE` | `lore_branch_merge_conflict_file_event_data_t` | Emitted for each file still in conflict |
/// | `LORE_EVENT_BRANCH_MERGE_LINK_PIN_CONFLICT` | `lore_branch_merge_link_pin_conflict_event_data_t` | Emitted for each link row still awaiting a side |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_merge_conflicts_list_async(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMergeConflictsListArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreBranchMergeUnresolveArgs = crate::branch::LoreBranchMergeUnresolveArgs;

/// Mark conflicting files in a merge as unresolved.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops before each path it marks and once before it stores the staged changes. Stopped there,
/// nothing changes: the staged changes stay as they were. Storing the staged changes takes no
/// cancel, and the staged changes bound it. Events sent before the cancel are still delivered. On a
/// virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_MERGE_UNRESOLVE_FILE` | `lore_branch_merge_unresolve_file_event_data_t` | Emitted for each path marked as unresolved: each conflict named, and each directory above it that carries a conflict of its own and was marked resolved |
/// | `LORE_EVENT_BRANCH_MERGE_UNRESOLVE_REVISION` | `lore_branch_merge_unresolve_revision_event_data_t` | Emitted with the updated staged revision after unresolve completes |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_merge_unresolve(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMergeUnresolveArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_branch_merge_unresolve`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops before each path it marks and once before it stores the staged changes. Stopped there,
/// nothing changes: the staged changes stay as they were. Storing the staged changes takes no
/// cancel, and the staged changes bound it. Events sent before the cancel are still delivered. On a
/// virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_MERGE_UNRESOLVE_FILE` | `lore_branch_merge_unresolve_file_event_data_t` | Emitted for each path marked as unresolved: each conflict named, and each directory above it that carries a conflict of its own and was marked resolved |
/// | `LORE_EVENT_BRANCH_MERGE_UNRESOLVE_REVISION` | `lore_branch_merge_unresolve_revision_event_data_t` | Emitted with the updated staged revision after unresolve completes |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_merge_unresolve_async(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMergeUnresolveArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreBranchMergeIntoArgs = crate::branch::LoreBranchMergeIntoArgs;

/// Merge the current branch into a target branch.
///
/// A target branch whose latest revision the current branch has not merged fails with
/// `LORE_ERROR_CODE_BRANCH_ADVANCED`, before anything is written. With metadata entries or an
/// inherit list, metadata over the 1 MiB limit on any revision the merge commits fails with
/// `LORE_ERROR_CODE_OVERSIZED`, before it commits any.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_MERGE_INTO_FILE_BEGIN` | `lore_branch_merge_into_file_begin_event_data_t` | Emitted when starting to merge files into the target branch |
/// | `LORE_EVENT_BRANCH_MERGE_INTO_FILE` | `lore_branch_merge_into_file_event_data_t` | Emitted for each file being merged into the target branch |
/// | `LORE_EVENT_BRANCH_MERGE_INTO_FILE_END` | `lore_branch_merge_into_file_end_event_data_t` | Emitted after all files have been merged |
/// | `LORE_EVENT_BRANCH_MERGE_INTO_FRAGMENT_BEGIN` | `lore_branch_merge_into_fragment_begin_event_data_t` | Emitted when starting fragment transfer for a file |
/// | `LORE_EVENT_BRANCH_MERGE_INTO_FRAGMENT_PROGRESS` | `lore_branch_merge_into_fragment_progress_event_data_t` | Emitted periodically during fragment transfer |
/// | `LORE_EVENT_BRANCH_MERGE_INTO_FRAGMENT_END` | `lore_branch_merge_into_fragment_end_event_data_t` | Emitted when fragment transfer for a file completes |
/// | `LORE_EVENT_BRANCH_MERGE_INTO_REVISION` | `lore_branch_merge_into_revision_event_data_t` | Emitted with the resulting revision after the merge into is complete |
/// | `LORE_EVENT_BRANCH_MERGE_INTO_SYNC_BEGIN` | `lore_branch_merge_into_sync_begin_event_data_t` | Emitted when starting to apply the changes on the target state |
/// | `LORE_EVENT_BRANCH_MERGE_INTO_SYNC_END` | `lore_branch_merge_into_sync_end_event_data_t` | Emitted after applying the changes on the target state is complete |
/// | `LORE_EVENT_REVISION_COMMIT_BEGIN` | `lore_revision_commit_begin_event_data_t` | Emitted when auto-commit starts (if no conflicts) |
/// | `LORE_EVENT_REVISION_COMMIT_PROGRESS` | `lore_revision_commit_progress_event_data_t` | Emitted periodically during auto-commit file processing |
/// | `LORE_EVENT_REVISION_COMMIT_END` | `lore_revision_commit_end_event_data_t` | Emitted when auto-commit file processing completes |
/// | `LORE_EVENT_REVISION_COMMIT_REVISION` | `lore_revision_commit_revision_event_data_t` | Emitted with the committed revision details |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted during changes realization |
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for each metadata entry of the committed revision |
/// | `LORE_EVENT_FRAGMENT_WRITE` | `lore_fragment_write_event_data_t` | Emitted for each file fragment written or deduplicated during commit |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_merge_into(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMergeIntoArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_branch_merge_into`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_MERGE_INTO_FILE_BEGIN` | `lore_branch_merge_into_file_begin_event_data_t` | Emitted when starting to merge files into the target branch |
/// | `LORE_EVENT_BRANCH_MERGE_INTO_FILE` | `lore_branch_merge_into_file_event_data_t` | Emitted for each file being merged into the target branch |
/// | `LORE_EVENT_BRANCH_MERGE_INTO_FILE_END` | `lore_branch_merge_into_file_end_event_data_t` | Emitted after all files have been merged |
/// | `LORE_EVENT_BRANCH_MERGE_INTO_FRAGMENT_BEGIN` | `lore_branch_merge_into_fragment_begin_event_data_t` | Emitted when starting fragment transfer for a file |
/// | `LORE_EVENT_BRANCH_MERGE_INTO_FRAGMENT_PROGRESS` | `lore_branch_merge_into_fragment_progress_event_data_t` | Emitted periodically during fragment transfer |
/// | `LORE_EVENT_BRANCH_MERGE_INTO_FRAGMENT_END` | `lore_branch_merge_into_fragment_end_event_data_t` | Emitted when fragment transfer for a file completes |
/// | `LORE_EVENT_BRANCH_MERGE_INTO_REVISION` | `lore_branch_merge_into_revision_event_data_t` | Emitted with the resulting revision after the merge into is complete |
/// | `LORE_EVENT_BRANCH_MERGE_INTO_SYNC_BEGIN` | `lore_branch_merge_into_sync_begin_event_data_t` | Emitted when starting to apply the changes on the target state |
/// | `LORE_EVENT_BRANCH_MERGE_INTO_SYNC_END` | `lore_branch_merge_into_sync_end_event_data_t` | Emitted after applying the changes on the target state is complete |
/// | `LORE_EVENT_REVISION_COMMIT_BEGIN` | `lore_revision_commit_begin_event_data_t` | Emitted when auto-commit starts (if no conflicts) |
/// | `LORE_EVENT_REVISION_COMMIT_PROGRESS` | `lore_revision_commit_progress_event_data_t` | Emitted periodically during auto-commit file processing |
/// | `LORE_EVENT_REVISION_COMMIT_END` | `lore_revision_commit_end_event_data_t` | Emitted when auto-commit file processing completes |
/// | `LORE_EVENT_REVISION_COMMIT_REVISION` | `lore_revision_commit_revision_event_data_t` | Emitted with the committed revision details |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted during changes realization |
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for each metadata entry of the committed revision |
/// | `LORE_EVENT_FRAGMENT_WRITE` | `lore_fragment_write_event_data_t` | Emitted for each file fragment written or deduplicated during commit |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_merge_into_async(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMergeIntoArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreBranchMergeResolveArgs = crate::branch::LoreBranchMergeResolveArgs;

/// Mark conflicting files in a merge as resolved.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads of the merge, of the links and of the files it resolves, and once just before
/// its first write. Those reads check each file for conflict markers, and refuse where the call
/// keeps a file of the instance's repository twice, with `LORE_ERROR_CODE_NOT_SUPPORTED`, or where
/// moving the current branch's file from another path to the path resolved, or removing it there
/// where only the working tree holds it, loses local work at that other path, with
/// `LORE_ERROR_CODE_LOCAL_MODIFICATIONS`. Where a direct read doesn't find the current revision's
/// copy of a resolved file, as where the branches recorded the file under different internal
/// identifiers or the current revision lacks it, those reads also compare the current revision with
/// the other side, once, until they find each such copy, and to the end where the current revision
/// lacks one. Where a direct read finds no copy in a side of a file the call keeps, they also walk
/// the directories holding staged changes, once, for another copy of each such file. Stopped there,
/// it resolves nothing: the working tree and the staged changes stay as they were. The reads in
/// flight finish first, which bounds the time from the cancel to `LORE_EVENT_COMPLETE`. From its
/// first write to the end of the call it takes no cancel: it marks each file resolved, moving the
/// current branch's file to the path resolved or removing it, settles the links, marks resolved
/// each directory above the files and link mounts it settles that carries a conflict of its own and
/// holds no conflict left, stores the staged changes and creates the branches of the links on the
/// remote, which the paths named, the links and what is staged below each such directory bound.
/// Events sent before the cancel are still delivered. On a virtual instance the call does not take
/// a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_MERGE_RESOLVE_FILE` | `lore_branch_merge_resolve_file_event_data_t` | Emitted for each path marked as resolved: each file, and each directory that carries a conflict of its own, once nothing below it is in conflict |
/// | `LORE_EVENT_BRANCH_MERGE_LINK_PIN_RESOLVED` | `lore_branch_merge_link_pin_resolved_event_data_t` | Emitted for each link row settled, naming the side it was settled to |
/// | `LORE_EVENT_BRANCH_MERGE_RESOLVE_REVISION` | `lore_branch_merge_resolve_revision_event_data_t` | Emitted with the updated staged revision after resolve completes |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_merge_resolve(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMergeResolveArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_branch_merge_resolve`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads of the merge, of the links and of the files it resolves, and once just before
/// its first write. Those reads check each file for conflict markers, and refuse where the call
/// keeps a file of the instance's repository twice, with `LORE_ERROR_CODE_NOT_SUPPORTED`, or where
/// moving the current branch's file from another path to the path resolved, or removing it there
/// where only the working tree holds it, loses local work at that other path, with
/// `LORE_ERROR_CODE_LOCAL_MODIFICATIONS`. Where a direct read doesn't find the current revision's
/// copy of a resolved file, as where the branches recorded the file under different internal
/// identifiers or the current revision lacks it, those reads also compare the current revision with
/// the other side, once, until they find each such copy, and to the end where the current revision
/// lacks one. Where a direct read finds no copy in a side of a file the call keeps, they also walk
/// the directories holding staged changes, once, for another copy of each such file. Stopped there,
/// it resolves nothing: the working tree and the staged changes stay as they were. The reads in
/// flight finish first, which bounds the time from the cancel to `LORE_EVENT_COMPLETE`. From its
/// first write to the end of the call it takes no cancel: it marks each file resolved, moving the
/// current branch's file to the path resolved or removing it, settles the links, marks resolved
/// each directory above the files and link mounts it settles that carries a conflict of its own and
/// holds no conflict left, stores the staged changes and creates the branches of the links on the
/// remote, which the paths named, the links and what is staged below each such directory bound.
/// Events sent before the cancel are still delivered. On a virtual instance the call does not take
/// a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_MERGE_RESOLVE_FILE` | `lore_branch_merge_resolve_file_event_data_t` | Emitted for each path marked as resolved: each file, and each directory that carries a conflict of its own, once nothing below it is in conflict |
/// | `LORE_EVENT_BRANCH_MERGE_LINK_PIN_RESOLVED` | `lore_branch_merge_link_pin_resolved_event_data_t` | Emitted for each link row settled, naming the side it was settled to |
/// | `LORE_EVENT_BRANCH_MERGE_RESOLVE_REVISION` | `lore_branch_merge_resolve_revision_event_data_t` | Emitted with the updated staged revision after resolve completes |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_merge_resolve_async(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMergeResolveArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreBranchMergeResolveMineArgs = crate::branch::LoreBranchMergeResolveMineArgs;

/// Resolve a merge conflict by accepting the "mine" version of each conflicting file.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads of the paths it resolves and of the side it takes, and once just before its
/// first write. Those reads find what it writes at and beside each path, and refuse where that
/// loses local work, with `LORE_ERROR_CODE_LOCAL_MODIFICATIONS`, or keeps a file of the instance's
/// repository twice, with `LORE_ERROR_CODE_NOT_SUPPORTED`. Where a direct read doesn't find the
/// current revision's copy of a conflicted file, as where the branches recorded the file under
/// different internal identifiers or the current revision lacks it, those reads also compare the
/// current revision with the side it doesn't take, once, until they find each such copy, and to the
/// end where the current revision lacks one. Where a direct read finds no copy in a side of a file
/// it keeps or deletes, those reads also walk the directories holding staged changes, once, for
/// another copy of each such file. Stopped there, it resolves nothing: the working tree and the
/// staged changes stay as they were. The reads in flight finish first, which bounds the time from
/// the cancel to `LORE_EVENT_COMPLETE`. From its first write to the end of the call it takes no
/// cancel: it writes the side it takes over each path, stages the files and directories, not links,
/// that the view leaves out below a directory it puts back, settles the links, marks resolved each
/// directory above the conflicts it settles that carries a conflict of its own and holds no
/// conflict left, and stores the staged changes, which the paths named, the directories it puts
/// back, the links and what is staged below each directory it marks bound. Events sent before the
/// cancel are still delivered. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_MERGE_RESOLVE_FILE` | `lore_branch_merge_resolve_file_event_data_t` | Emitted for each directory with a conflict of its own that holds a conflict the resolve settles by keeping "mine", once nothing below it is in conflict; not for the conflicts it settles, nor for a directory it settles whole, which held no conflict below it, or deletes as it empties it |
/// | `LORE_EVENT_BRANCH_MERGE_LINK_PIN_RESOLVED` | `lore_branch_merge_link_pin_resolved_event_data_t` | Emitted for each link row settled, naming the side it was settled to |
/// | `LORE_EVENT_BRANCH_MERGE_RESOLVE_REVISION` | `lore_branch_merge_resolve_revision_event_data_t` | Emitted with the updated staged revision |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_merge_resolve_mine(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMergeResolveMineArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_branch_merge_resolve_mine`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads of the paths it resolves and of the side it takes, and once just before its
/// first write. Those reads find what it writes at and beside each path, and refuse where that
/// loses local work, with `LORE_ERROR_CODE_LOCAL_MODIFICATIONS`, or keeps a file of the instance's
/// repository twice, with `LORE_ERROR_CODE_NOT_SUPPORTED`. Where a direct read doesn't find the
/// current revision's copy of a conflicted file, as where the branches recorded the file under
/// different internal identifiers or the current revision lacks it, those reads also compare the
/// current revision with the side it doesn't take, once, until they find each such copy, and to the
/// end where the current revision lacks one. Where a direct read finds no copy in a side of a file
/// it keeps or deletes, those reads also walk the directories holding staged changes, once, for
/// another copy of each such file. Stopped there, it resolves nothing: the working tree and the
/// staged changes stay as they were. The reads in flight finish first, which bounds the time from
/// the cancel to `LORE_EVENT_COMPLETE`. From its first write to the end of the call it takes no
/// cancel: it writes the side it takes over each path, stages the files and directories, not links,
/// that the view leaves out below a directory it puts back, settles the links, marks resolved each
/// directory above the conflicts it settles that carries a conflict of its own and holds no
/// conflict left, and stores the staged changes, which the paths named, the directories it puts
/// back, the links and what is staged below each directory it marks bound. Events sent before the
/// cancel are still delivered. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_MERGE_RESOLVE_FILE` | `lore_branch_merge_resolve_file_event_data_t` | Emitted for each directory with a conflict of its own that holds a conflict the resolve settles by keeping "mine", once nothing below it is in conflict; not for the conflicts it settles, nor for a directory it settles whole, which held no conflict below it, or deletes as it empties it |
/// | `LORE_EVENT_BRANCH_MERGE_LINK_PIN_RESOLVED` | `lore_branch_merge_link_pin_resolved_event_data_t` | Emitted for each link row settled, naming the side it was settled to |
/// | `LORE_EVENT_BRANCH_MERGE_RESOLVE_REVISION` | `lore_branch_merge_resolve_revision_event_data_t` | Emitted with the updated staged revision |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_merge_resolve_mine_async(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMergeResolveMineArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreBranchMergeResolveTheirsArgs = crate::branch::LoreBranchMergeResolveTheirsArgs;

/// Resolve a merge conflict by accepting the "theirs" version of each conflicting file.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads of the paths it resolves and of the side it takes, and once just before its
/// first write. Those reads find what it writes at and beside each path, and refuse where that
/// loses local work, with `LORE_ERROR_CODE_LOCAL_MODIFICATIONS`, or keeps a file of the instance's
/// repository twice, with `LORE_ERROR_CODE_NOT_SUPPORTED`. Where a direct read doesn't find the
/// current revision's copy of a conflicted file, as where the branches recorded the file under
/// different internal identifiers or the current revision lacks it, those reads also compare the
/// current revision with the side it takes, once, until they find each such copy, and to the end
/// where the current revision lacks one. For a path the view leaves out, where a direct read
/// doesn't settle whether the side it takes holds the current revision's file there elsewhere, they
/// also compare that side with the current revision, once, until they find each such file, and to
/// the end where that side lacks one. Where a direct read finds no copy in a side of a file it
/// keeps, they also walk the directories holding staged changes, once, for another copy of each
/// such file. Stopped there, it resolves nothing: the working tree and the staged changes stay as
/// they were. The reads in flight finish first, which bounds the time from the cancel to
/// `LORE_EVENT_COMPLETE`. From its first write to the end of the call it takes no cancel: it writes
/// the side it takes over each path, stages the files and directories, not links, that the view
/// leaves out below a directory it puts back, settles the links, marks resolved each directory
/// above the conflicts it settles that carries a conflict of its own and holds no conflict left,
/// and stores the staged changes, which the paths named, the directories it puts back, the links
/// and what is staged below each directory it marks bound. Events sent before the cancel are still
/// delivered. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_MERGE_RESOLVE_FILE` | `lore_branch_merge_resolve_file_event_data_t` | Emitted for each directory with a conflict of its own that holds a conflict the resolve settles by keeping "theirs", once nothing below it is in conflict; not for the conflicts it settles, nor for a directory it settles whole, which held no conflict below it, or deletes as it empties it |
/// | `LORE_EVENT_BRANCH_MERGE_LINK_PIN_RESOLVED` | `lore_branch_merge_link_pin_resolved_event_data_t` | Emitted for each link row settled, naming the side it was settled to |
/// | `LORE_EVENT_BRANCH_MERGE_RESOLVE_REVISION` | `lore_branch_merge_resolve_revision_event_data_t` | Emitted with the updated staged revision |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_merge_resolve_theirs(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMergeResolveTheirsArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_branch_merge_resolve_theirs`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads of the paths it resolves and of the side it takes, and once just before its
/// first write. Those reads find what it writes at and beside each path, and refuse where that
/// loses local work, with `LORE_ERROR_CODE_LOCAL_MODIFICATIONS`, or keeps a file of the instance's
/// repository twice, with `LORE_ERROR_CODE_NOT_SUPPORTED`. Where a direct read doesn't find the
/// current revision's copy of a conflicted file, as where the branches recorded the file under
/// different internal identifiers or the current revision lacks it, those reads also compare the
/// current revision with the side it takes, once, until they find each such copy, and to the end
/// where the current revision lacks one. For a path the view leaves out, where a direct read
/// doesn't settle whether the side it takes holds the current revision's file there elsewhere, they
/// also compare that side with the current revision, once, until they find each such file, and to
/// the end where that side lacks one. Where a direct read finds no copy in a side of a file it
/// keeps, they also walk the directories holding staged changes, once, for another copy of each
/// such file. Stopped there, it resolves nothing: the working tree and the staged changes stay as
/// they were. The reads in flight finish first, which bounds the time from the cancel to
/// `LORE_EVENT_COMPLETE`. From its first write to the end of the call it takes no cancel: it writes
/// the side it takes over each path, stages the files and directories, not links, that the view
/// leaves out below a directory it puts back, settles the links, marks resolved each directory
/// above the conflicts it settles that carries a conflict of its own and holds no conflict left,
/// and stores the staged changes, which the paths named, the directories it puts back, the links
/// and what is staged below each directory it marks bound. Events sent before the cancel are still
/// delivered. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_MERGE_RESOLVE_FILE` | `lore_branch_merge_resolve_file_event_data_t` | Emitted for each directory with a conflict of its own that holds a conflict the resolve settles by keeping "theirs", once nothing below it is in conflict; not for the conflicts it settles, nor for a directory it settles whole, which held no conflict below it, or deletes as it empties it |
/// | `LORE_EVENT_BRANCH_MERGE_LINK_PIN_RESOLVED` | `lore_branch_merge_link_pin_resolved_event_data_t` | Emitted for each link row settled, naming the side it was settled to |
/// | `LORE_EVENT_BRANCH_MERGE_RESOLVE_REVISION` | `lore_branch_merge_resolve_revision_event_data_t` | Emitted with the updated staged revision |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_merge_resolve_theirs_async(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMergeResolveTheirsArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreBranchMergeRestartArgs = crate::branch::LoreBranchMergeRestartArgs;

/// Restart an in-progress merge, re-materializing conflicted files.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads of the merge it restarts, in the three-way diff, and once just before its
/// first write, the reset of the conflicting paths it names. Stopped there, it writes nothing: the
/// working tree and the staged changes stay as they were. The reads in flight finish first, which
/// bounds the time from the cancel to `LORE_EVENT_COMPLETE`. From its first write to the end of the
/// call it takes no cancel: it writes the paths it names and stores the staged changes, which those
/// paths bound. Events sent before the cancel are still delivered. On a virtual instance the call
/// does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_MERGE_CONFLICT_FILE` | `lore_branch_merge_conflict_file_event_data_t` | Emitted for each file with a remaining merge conflict |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted during file realization during restart |
/// | `LORE_EVENT_REVISION_SYNC_FILE` | `lore_revision_sync_file_event_data_t` | Emitted for each file re-materialized during restart |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_merge_restart(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMergeRestartArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_branch_merge_restart`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads of the merge it restarts, in the three-way diff, and once just before its
/// first write, the reset of the conflicting paths it names. Stopped there, it writes nothing: the
/// working tree and the staged changes stay as they were. The reads in flight finish first, which
/// bounds the time from the cancel to `LORE_EVENT_COMPLETE`. From its first write to the end of the
/// call it takes no cancel: it writes the paths it names and stores the staged changes, which those
/// paths bound. Events sent before the cancel are still delivered. On a virtual instance the call
/// does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_MERGE_CONFLICT_FILE` | `lore_branch_merge_conflict_file_event_data_t` | Emitted for each file with a remaining merge conflict |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted during file realization during restart |
/// | `LORE_EVENT_REVISION_SYNC_FILE` | `lore_revision_sync_file_event_data_t` | Emitted for each file re-materialized during restart |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_merge_restart_async(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMergeRestartArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreBranchMergeStartArgs = crate::branch::LoreBranchMergeStartArgs;

/// Start a merge from another branch into the current branch.
///
/// With metadata entries or an inherit list, metadata over the 1 MiB limit on any revision the
/// merge stages, or, unless `no_commit` is set, on what the commit of the merge records, fails with
/// `LORE_ERROR_CODE_OVERSIZED`, before the working tree or the staged state changes.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads of the branch, the history and the links it merges, in the three-way diffs
/// that come before it applies the merge, and once just before the apply. Stopped there, the
/// working tree, the staged changes and the merge state stay as they were. Where `link` is empty
/// and the staged changes hold dirty marks alone, the call records those marks for the commit of
/// the merge before it reads the history, and a stop after that leaves the record, which only a
/// commit with the same two parents uses to mark those paths dirty again; a merge that fails there,
/// or a process killed there, leaves it too. The reads and the check of the working tree in flight
/// finish first, which bounds the time from the cancel to `LORE_EVENT_COMPLETE`. From the apply to
/// the end of the call it takes no cancel: it checks and writes the working tree, writes the staged
/// changes and the merge records of the links, creates the branches of the links on the remote, and
/// commits the merge unless `no_commit` is set or it stops on conflicts, which the changes merged,
/// the links merged and the files committed bound. Where the merge or the revision merged in
/// changed a file that the other holds at neither its path nor its node id, or doesn't hold,
/// committing each merge revision also compares it with the revision merged in once to record the
/// file's history, which bounds the stretch too. Events sent before the cancel are still delivered.
/// On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_MERGE_START_BEGIN` | `lore_branch_merge_start_begin_event_data_t` | Emitted when merge begins, includes source branch and revision info |
/// | `LORE_EVENT_BRANCH_MERGE_START_END` | `lore_branch_merge_start_end_event_data_t` | Emitted when merge operation completes, includes sync stats and conflict flag |
/// | `LORE_EVENT_BRANCH_MERGE_CONFLICT_FILE` | `lore_branch_merge_conflict_file_event_data_t` | Emitted for each file with an unresolved merge conflict |
/// | `LORE_EVENT_BRANCH_MERGE_LINK_PIN_CONFLICT` | `lore_branch_merge_link_pin_conflict_event_data_t` | Emitted for each link row both branches changed, which the merge holds open |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted during the apply_diff phase of the merge |
/// | `LORE_EVENT_REVISION_SYNC_FILE` | `lore_revision_sync_file_event_data_t` | Emitted for each file modified during merge realization |
/// | `LORE_EVENT_FILE_STAGE_FILE` | `lore_file_stage_file_event_data_t` | Emitted for each file staged for deletion during merge realization |
/// | `LORE_EVENT_REVISION_COMMIT_BEGIN` | `lore_revision_commit_begin_event_data_t` | Emitted when auto-commit starts (no conflicts, no_commit=false) |
/// | `LORE_EVENT_REVISION_COMMIT_PROGRESS` | `lore_revision_commit_progress_event_data_t` | Emitted periodically during auto-commit |
/// | `LORE_EVENT_REVISION_COMMIT_END` | `lore_revision_commit_end_event_data_t` | Emitted when auto-commit file processing completes |
/// | `LORE_EVENT_REVISION_COMMIT_REVISION` | `lore_revision_commit_revision_event_data_t` | Emitted with the committed revision details |
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for each metadata entry of the committed revision |
/// | `LORE_EVENT_FRAGMENT_WRITE` | `lore_fragment_write_event_data_t` | Emitted for each fragment written during auto-commit |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_merge_start(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMergeStartArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_branch_merge_start`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads of the branch, the history and the links it merges, in the three-way diffs
/// that come before it applies the merge, and once just before the apply. Stopped there, the
/// working tree, the staged changes and the merge state stay as they were. Where `link` is empty
/// and the staged changes hold dirty marks alone, the call records those marks for the commit of
/// the merge before it reads the history, and a stop after that leaves the record, which only a
/// commit with the same two parents uses to mark those paths dirty again; a merge that fails there,
/// or a process killed there, leaves it too. The reads and the check of the working tree in flight
/// finish first, which bounds the time from the cancel to `LORE_EVENT_COMPLETE`. From the apply to
/// the end of the call it takes no cancel: it checks and writes the working tree, writes the staged
/// changes and the merge records of the links, creates the branches of the links on the remote, and
/// commits the merge unless `no_commit` is set or it stops on conflicts, which the changes merged,
/// the links merged and the files committed bound. Where the merge or the revision merged in
/// changed a file that the other holds at neither its path nor its node id, or doesn't hold,
/// committing each merge revision also compares it with the revision merged in once to record the
/// file's history, which bounds the stretch too. Events sent before the cancel are still delivered.
/// On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_MERGE_START_BEGIN` | `lore_branch_merge_start_begin_event_data_t` | Emitted when merge begins, includes source branch and revision info |
/// | `LORE_EVENT_BRANCH_MERGE_START_END` | `lore_branch_merge_start_end_event_data_t` | Emitted when merge operation completes, includes sync stats and conflict flag |
/// | `LORE_EVENT_BRANCH_MERGE_CONFLICT_FILE` | `lore_branch_merge_conflict_file_event_data_t` | Emitted for each file with an unresolved merge conflict |
/// | `LORE_EVENT_BRANCH_MERGE_LINK_PIN_CONFLICT` | `lore_branch_merge_link_pin_conflict_event_data_t` | Emitted for each link row both branches changed, which the merge holds open |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted during the apply_diff phase of the merge |
/// | `LORE_EVENT_REVISION_SYNC_FILE` | `lore_revision_sync_file_event_data_t` | Emitted for each file modified during merge realization |
/// | `LORE_EVENT_FILE_STAGE_FILE` | `lore_file_stage_file_event_data_t` | Emitted for each file staged for deletion during merge realization |
/// | `LORE_EVENT_REVISION_COMMIT_BEGIN` | `lore_revision_commit_begin_event_data_t` | Emitted when auto-commit starts (no conflicts, no_commit=false) |
/// | `LORE_EVENT_REVISION_COMMIT_PROGRESS` | `lore_revision_commit_progress_event_data_t` | Emitted periodically during auto-commit |
/// | `LORE_EVENT_REVISION_COMMIT_END` | `lore_revision_commit_end_event_data_t` | Emitted when auto-commit file processing completes |
/// | `LORE_EVENT_REVISION_COMMIT_REVISION` | `lore_revision_commit_revision_event_data_t` | Emitted with the committed revision details |
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for each metadata entry of the committed revision |
/// | `LORE_EVENT_FRAGMENT_WRITE` | `lore_fragment_write_event_data_t` | Emitted for each fragment written during auto-commit |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_merge_start_async(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMergeStartArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreBranchSwitchArgs = crate::branch::LoreBranchSwitchArgs;

/// Switch to a different branch and update the working directory.
///
/// Where the call carries uncommitted edits to another branch, it logs a warning naming each file
/// with an edit marked dirty, or staged where the call is forced, whose lock the branch it leaves
/// holds for the caller, with the `lore` command that moves the lock, or, where the branches are in
/// different scopes, the one that locks the file on the branch it comes to, and moves none. It
/// reads those locks from the server, only where an edit was carried, the server serves causal
/// locks and the call is neither offline, local nor a dry run, and completes with its own status
/// where that read fails.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops where `lore_revision_sync` stops, while it reads the
/// remote and walks the history to choose the revision it lands on, before it creates locally a
/// branch only the remote holds, and in a bare switch once it has chosen the revision. A stopped
/// call leaves what a stopped `lore_revision_sync` leaves, with each branch it created locally
/// where only the remote held it, a parent before its child, and the name of a branch named by its
/// ID recorded.
///
/// Once past the stop of its sync after the last change, or the stop of a bare switch once it has
/// chosen its revision, the call runs to its end and completes with its own status: the records of
/// the sync, then the branch's latest, the anchor, the staged changes, and each layer's branch and
/// files. That stretch grows as the one of `lore_revision_sync` does, and with the files of the
/// layers. A cancel after it stops at most the read of the locks on the edits the call carried, and
/// the call completes with its own status. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_SWITCH_BEGIN` | `lore_branch_switch_begin_event_data_t` | Emitted when branch switch starts |
/// | `LORE_EVENT_BRANCH_SWITCH_END` | `lore_branch_switch_end_event_data_t` | Emitted when branch switch completes successfully |
/// | `LORE_EVENT_REVISION_SYNC_TARGET` | `lore_revision_sync_target_event_data_t` | Emitted with target revision info after resolving the switch target |
/// | `LORE_EVENT_REVISION_SYNC_FILE` | `lore_revision_sync_file_event_data_t` | Emitted for each file modified/added/deleted during switch |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted periodically during file realization |
/// | `LORE_EVENT_REVISION_SYNC_REVISION` | `lore_revision_sync_revision_event_data_t` | Emitted with the resulting revision after switch |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted for each path excluded by view or ignore filters |
/// | `LORE_EVENT_REVISION_RESOLVE` | `lore_revision_resolve_event_data_t` | Emitted when resolving a revision number |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_switch(
    globals: &LoreGlobalArgs,
    args: &LoreBranchSwitchArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_branch_switch`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops where `lore_revision_sync` stops, while it reads the
/// remote and walks the history to choose the revision it lands on, before it creates locally a
/// branch only the remote holds, and in a bare switch once it has chosen the revision. A stopped
/// call leaves what a stopped `lore_revision_sync` leaves, with each branch it created locally
/// where only the remote held it, a parent before its child, and the name of a branch named by its
/// ID recorded.
///
/// Once past the stop of its sync after the last change, or the stop of a bare switch once it has
/// chosen its revision, the call runs to its end and completes with its own status: the records of
/// the sync, then the branch's latest, the anchor, the staged changes, and each layer's branch and
/// files. That stretch grows as the one of `lore_revision_sync` does, and with the files of the
/// layers. A cancel after it stops at most the read of the locks on the edits the call carried, and
/// the call completes with its own status. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_SWITCH_BEGIN` | `lore_branch_switch_begin_event_data_t` | Emitted when branch switch starts |
/// | `LORE_EVENT_BRANCH_SWITCH_END` | `lore_branch_switch_end_event_data_t` | Emitted when branch switch completes successfully |
/// | `LORE_EVENT_REVISION_SYNC_TARGET` | `lore_revision_sync_target_event_data_t` | Emitted with target revision info after resolving the switch target |
/// | `LORE_EVENT_REVISION_SYNC_FILE` | `lore_revision_sync_file_event_data_t` | Emitted for each file modified/added/deleted during switch |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted periodically during file realization |
/// | `LORE_EVENT_REVISION_SYNC_REVISION` | `lore_revision_sync_revision_event_data_t` | Emitted with the resulting revision after switch |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted for each path excluded by view or ignore filters |
/// | `LORE_EVENT_REVISION_RESOLVE` | `lore_revision_resolve_event_data_t` | Emitted when resolving a revision number |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_switch_async(
    globals: &LoreGlobalArgs,
    args: &LoreBranchSwitchArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreBranchResetArgs = crate::branch::LoreBranchResetArgs;

/// Reset the current branch to a specific revision.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_RESET` | `lore_branch_reset_event_data_t` | Emitted when the branch has been reset to the target revision |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_reset(
    globals: &LoreGlobalArgs,
    args: &LoreBranchResetArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_branch_reset`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_RESET` | `lore_branch_reset_event_data_t` | Emitted when the branch has been reset to the target revision |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_reset_async(
    globals: &LoreGlobalArgs,
    args: &LoreBranchResetArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreBranchLatestListArgs = crate::branch::LoreBranchLatestListArgs;

/// List the revisions the LATEST of a branch has held, most recent first.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_LATEST_LIST_ENTRY` | `lore_branch_latest_list_entry_event_data_t` | Emitted for each revision the branch LATEST has held, most recent first |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_latest_list(
    globals: &LoreGlobalArgs,
    args: &LoreBranchLatestListArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_branch_latest_list`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_LATEST_LIST_ENTRY` | `lore_branch_latest_list_entry_event_data_t` | Emitted for each revision the branch LATEST has held, most recent first |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_latest_list_async(
    globals: &LoreGlobalArgs,
    args: &LoreBranchLatestListArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreBranchPushArgs = crate::branch::LoreBranchPushArgs;

/// Push local branch commits to the remote repository.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_PUSH` | `lore_branch_push_event_data_t` | Emitted when push begins, includes branch name and revision info |
/// | `LORE_EVENT_BRANCH_PUSH_BRANCH_CREATE_BEGIN` | `lore_branch_push_branch_create_begin_event_data_t` | Emitted when creating the remote branch (first push) |
/// | `LORE_EVENT_BRANCH_PUSH_BRANCH_CREATE_END` | `lore_branch_push_branch_create_end_event_data_t` | Emitted when remote branch creation completes |
/// | `LORE_EVENT_BRANCH_PUSH_REVISION_UPDATE_BEGIN` | `lore_branch_push_revision_update_begin_event_data_t` | Emitted when updating a revision on the remote |
/// | `LORE_EVENT_BRANCH_PUSH_REVISION_UPDATE_END` | `lore_branch_push_revision_update_end_event_data_t` | Emitted when a revision update completes |
/// | `LORE_EVENT_BRANCH_PUSH_FRAGMENT_BEGIN` | `lore_branch_push_fragment_begin_event_data_t` | Emitted when uploading fragment data begins |
/// | `LORE_EVENT_BRANCH_PUSH_FRAGMENT_PROGRESS` | `lore_branch_push_fragment_progress_event_data_t` | Emitted periodically during fragment upload |
/// | `LORE_EVENT_BRANCH_PUSH_FRAGMENT_END` | `lore_branch_push_fragment_end_event_data_t` | Emitted when fragment upload completes |
/// | `LORE_EVENT_BRANCH_PUSH_REVISION_PUSH_BEGIN` | `lore_branch_push_revision_push_begin_event_data_t` | Emitted when pushing a revision to the remote begins |
/// | `LORE_EVENT_BRANCH_PUSH_REVISION_PUSH_UPDATE` | `lore_branch_push_revision_push_update_event_data_t` | Emitted with progress updates during revision push |
/// | `LORE_EVENT_BRANCH_PUSH_REVISION_PUSH_END` | `lore_branch_push_revision_push_end_event_data_t` | Emitted when revision push completes |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_push(
    globals: &LoreGlobalArgs,
    args: &LoreBranchPushArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_branch_push`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Branch Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_PUSH` | `lore_branch_push_event_data_t` | Emitted when push begins, includes branch name and revision info |
/// | `LORE_EVENT_BRANCH_PUSH_BRANCH_CREATE_BEGIN` | `lore_branch_push_branch_create_begin_event_data_t` | Emitted when creating the remote branch (first push) |
/// | `LORE_EVENT_BRANCH_PUSH_BRANCH_CREATE_END` | `lore_branch_push_branch_create_end_event_data_t` | Emitted when remote branch creation completes |
/// | `LORE_EVENT_BRANCH_PUSH_REVISION_UPDATE_BEGIN` | `lore_branch_push_revision_update_begin_event_data_t` | Emitted when updating a revision on the remote |
/// | `LORE_EVENT_BRANCH_PUSH_REVISION_UPDATE_END` | `lore_branch_push_revision_update_end_event_data_t` | Emitted when a revision update completes |
/// | `LORE_EVENT_BRANCH_PUSH_FRAGMENT_BEGIN` | `lore_branch_push_fragment_begin_event_data_t` | Emitted when uploading fragment data begins |
/// | `LORE_EVENT_BRANCH_PUSH_FRAGMENT_PROGRESS` | `lore_branch_push_fragment_progress_event_data_t` | Emitted periodically during fragment upload |
/// | `LORE_EVENT_BRANCH_PUSH_FRAGMENT_END` | `lore_branch_push_fragment_end_event_data_t` | Emitted when fragment upload completes |
/// | `LORE_EVENT_BRANCH_PUSH_REVISION_PUSH_BEGIN` | `lore_branch_push_revision_push_begin_event_data_t` | Emitted when pushing a revision to the remote begins |
/// | `LORE_EVENT_BRANCH_PUSH_REVISION_PUSH_UPDATE` | `lore_branch_push_revision_push_update_event_data_t` | Emitted with progress updates during revision push |
/// | `LORE_EVENT_BRANCH_PUSH_REVISION_PUSH_END` | `lore_branch_push_revision_push_end_event_data_t` | Emitted when revision push completes |
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_push_async(
    globals: &LoreGlobalArgs,
    args: &LoreBranchPushArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreBranchMetadataGetArgs = crate::branch::LoreBranchMetadataGetArgs;

/// Retrieve branch metadata.
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_metadata_get(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMetadataGetArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_branch_metadata_get`.
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_metadata_get_async(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMetadataGetArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreBranchMetadataSetArgs = crate::branch::LoreBranchMetadataSetArgs;

/// Set branch metadata key-value pairs.
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_metadata_set(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMetadataSetArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_branch_metadata_set`.
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_metadata_set_async(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMetadataSetArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreBranchMetadataClearArgs = crate::branch::LoreBranchMetadataClearArgs;

/// Clear branch metadata keys.
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_metadata_clear(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMetadataClearArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_branch_metadata_clear`.
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_branch_metadata_clear_async(
    globals: &LoreGlobalArgs,
    args: &LoreBranchMetadataClearArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileInfoArgs = crate::file::LoreFileInfoArgs;

/// Retrieve metadata for one or more files in the repository.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_INFO` | `lore_file_info_event_data_t` | Emitted for each file with its metadata (size, hash, staged status, etc.) |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_info(
    globals: &LoreGlobalArgs,
    args: &LoreFileInfoArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_info`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_INFO` | `lore_file_info_event_data_t` | Emitted for each file with its metadata (size, hash, staged status, etc.) |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_info_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileInfoArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileDiffArgs = crate::file::LoreFileDiffArgs;

/// Show which files differ between two revisions.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_DIFF` | `lore_file_diff_event_data_t` | Emitted for each file that differs between the two revisions |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_diff(
    globals: &LoreGlobalArgs,
    args: &LoreFileDiffArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_diff`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_DIFF` | `lore_file_diff_event_data_t` | Emitted for each file that differs between the two revisions |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_diff_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileDiffArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileHashArgs = crate::file::LoreFileHashArgs;

/// Compute the hash of a local file for comparison with repository content.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_HASH` | `lore_file_hash_event_data_t` | Emitted with the computed hash and size of the specified file |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_hash(
    globals: &LoreGlobalArgs,
    args: &LoreFileHashArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_hash`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_HASH` | `lore_file_hash_event_data_t` | Emitted with the computed hash and size of the specified file |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_hash_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileHashArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileHistoryArgs = crate::file::LoreFileHistoryArgs;

/// Retrieve the revision history for a specific file.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_HISTORY` | `lore_file_history_event_data_t` | Emitted for each revision in which the file was modified |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_history(
    globals: &LoreGlobalArgs,
    args: &LoreFileHistoryArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_history`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_HISTORY` | `lore_file_history_event_data_t` | Emitted for each revision in which the file was modified |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_history_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileHistoryArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileAuditArgs = crate::file::LoreFileAuditArgs;

/// Attribute each line of a file to the revision that last changed it.
///
/// This call does not take a cancel yet.
///
/// One `LORE_EVENT_FILE_AUDIT` event carries each range of consecutive lines
/// sharing an attribution. Each range arrives as soon as the step of the walk
/// that resolves it ends. The walk resolves the most recently changed lines
/// first, so ranges arrive in that order, not in line order. Each range is
/// complete and never needs joining with another. A caller with what it needs
/// may stop reading; the events already delivered stand.
///
/// A range names its revision and repository, not the revision's metadata. Read
/// the metadata with `lore_revision_info`, once per distinct revision and
/// repository, passing the range's `repository` as its `repository`.
///
/// An error that ends the walk, such as a lost connection to the remote, ends
/// the audit: every line is still delivered, those the walk did not reach with
/// the outcome `LORE_FILE_AUDIT_OUTCOME_UNRESOLVED`, and `LORE_EVENT_COMPLETE`
/// carries the error.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_AUDIT` | `lore_file_audit_event_data_t` | Emitted for each range of consecutive lines sharing an attribution |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_audit(
    globals: &LoreGlobalArgs,
    args: &LoreFileAuditArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_audit`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_AUDIT` | `lore_file_audit_event_data_t` | Emitted for each range of consecutive lines sharing an attribution |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_audit_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileAuditArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileMetadataClearArgs = crate::file::LoreFileMetadataClearArgs;

/// Clear all metadata from a file.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_METADATA_CLEAR_FILE` | `lore_metadata_clear_file_event_data_t` | Emitted when metadata has been cleared for the file |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_metadata_clear(
    globals: &LoreGlobalArgs,
    args: &LoreFileMetadataClearArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_metadata_clear`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_METADATA_CLEAR_FILE` | `lore_metadata_clear_file_event_data_t` | Emitted when metadata has been cleared for the file |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_metadata_clear_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileMetadataClearArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileMetadataGetArgs = crate::file::LoreFileMetadataGetArgs;

/// Get a specific metadata key/value pair from a file.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for the requested metadata key/value pair |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_metadata_get(
    globals: &LoreGlobalArgs,
    args: &LoreFileMetadataGetArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_metadata_get`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for the requested metadata key/value pair |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_metadata_get_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileMetadataGetArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileMetadataListArgs = crate::file::LoreFileMetadataListArgs;

/// List all metadata key/value pairs associated with a file.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for each metadata key/value pair associated with the file |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_metadata_list(
    globals: &LoreGlobalArgs,
    args: &LoreFileMetadataListArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_metadata_list`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for each metadata key/value pair associated with the file |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_metadata_list_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileMetadataListArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileMetadataSetArgs = crate::file::LoreFileMetadataSetArgs;

/// Set a metadata key/value pair on a file.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_metadata_set(
    globals: &LoreGlobalArgs,
    args: &LoreFileMetadataSetArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_metadata_set`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_metadata_set_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileMetadataSetArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileUnmergeableSetArgs = crate::file::LoreFileUnmergeableSetArgs;

/// Give each file `paths` names the decision `decision`, a `lore_unmergeable_decision_t`, and stage
/// it. A path naming a directory stands for every file below it in the staged revision, except the
/// files below a link's mount. A file whose decision already is `decision` is left as it is; any
/// other is staged with the decision as an edit of it is staged: as added or moved where it is
/// staged so, as moved where it is marked dirty as moved, and as modified otherwise. Nothing on
/// disk changes. The next commit records the decision with what the working tree holds then, edits
/// not staged yet and a deletion included. Files the view leaves out are reached only where the
/// global `force` argument is set: otherwise a directory passes them by. A file the view leaves
/// out, with no file in the working tree at its path, keeps its committed content where only
/// decisions are staged for it. A path outside the repository, one the staged revision doesn't
/// hold, a deleted one, a file the staged revision doesn't track, one naming a link, its mount or
/// a path inside it, and, without `force`, one the view leaves out fail the call with
/// `LORE_ERROR_CODE_INVALID_ARGUMENTS` before any `LORE_EVENT_FILE_UNMERGEABLE`, and nothing is
/// staged. Each file's event holds the unmergeability the call leaves it with and what decided it,
/// as `lore_file_unmergeable_show` reports them: for `LORE_UNMERGEABLE_DECISION_AUTO`, the
/// repository's extension list, read as `lore_file_unmergeable_show` reads it.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_UNMERGEABLE` | `lore_file_unmergeable_event_data_t` | Emitted for each file, with the unmergeability the call leaves it with and a `lore_unmergeable_source_t` naming what decided it |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_unmergeable_set(
    globals: &LoreGlobalArgs,
    args: &LoreFileUnmergeableSetArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_unmergeable_set`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_UNMERGEABLE` | `lore_file_unmergeable_event_data_t` | Emitted for each file, with the unmergeability the call leaves it with and a `lore_unmergeable_source_t` naming what decided it |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_unmergeable_set_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileUnmergeableSetArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileUnmergeableShowArgs = crate::file::LoreFileUnmergeableShowArgs;

/// Report whether each file `paths` names is unmergeable, and what decided it, in the staged
/// revision: the file's own decision, or the repository's extension list for a file that carries
/// none. The list is read from the remote, or from the local store for a local or offline call and
/// where the remote can't be reached; where it can't be read, a file that needs it reports
/// `LORE_UNMERGEABLE_SOURCE_LIST_UNAVAILABLE`. A path naming a directory stands for every file
/// below it, the view or not, except the files below a link's mount. A path a forced
/// `lore_file_unmergeable_set` refuses fails the call with `LORE_ERROR_CODE_INVALID_ARGUMENTS`
/// before any `LORE_EVENT_FILE_UNMERGEABLE`. Changes nothing.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_UNMERGEABLE` | `lore_file_unmergeable_event_data_t` | Emitted for each file, with its unmergeability and a `lore_unmergeable_source_t` naming what decided it |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_unmergeable_show(
    globals: &LoreGlobalArgs,
    args: &LoreFileUnmergeableShowArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_unmergeable_show`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_UNMERGEABLE` | `lore_file_unmergeable_event_data_t` | Emitted for each file, with its unmergeability and a `lore_unmergeable_source_t` naming what decided it |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_unmergeable_show_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileUnmergeableShowArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileResetArgs = crate::file::LoreFileResetArgs;

/// Reset files to the state recorded in the current or target revision.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops while it resolves `revision`, reads the layers it resets paths in and looks for a file of
/// the revision in place of a layer's mount, reads the staged changes below the paths and lists the
/// staged links, before it puts back a staged link change below them, before each move marked with
/// `lore_file_dirty_move` it puts back, before each path, layer, directory entry and file it
/// resets, between two fragments of a file it writes, and once it has walked the paths. Stopped
/// there, it stores no staged changes: the staged changes and dirty marks of the instance and of
/// its layers stay as they were, but for the staged link changes it put back, which it stores
/// before it walks. The working tree can be part reset: files it wrote hold what the revision
/// holds, entries it deleted and moves it put back stay so, and other files hold what they held. A
/// file of several fragments whose write it stopped keeps what it held, or, with direct write, is
/// left part written. The `LORE_EVENT_FILE_RESET_FILE` events it sent can name files it did not
/// write, and a reset to the current revision can leave modified-time records for the files it
/// wrote, whose storing after the cancel takes a time that grows with those files and can include a
/// short wait for the file system's clock. The files in flight finish first, and each directory
/// whose removal it had started, such as an untracked one a purge removes, is removed to its end,
/// so those files and the size of those directories bound the time from the cancel to
/// `LORE_EVENT_COMPLETE`. It takes no cancel while it puts back staged link changes, which the link
/// changes bound, nor once it has walked the paths: it stores the staged changes of the instance
/// and of each layer, which the staged changes it changed and the layers bound. Events sent before
/// the cancel are still delivered. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_RESET_BEGIN` | `lore_file_reset_begin_event_data_t` | Emitted when reset starts, includes path count |
/// | `LORE_EVENT_FILE_RESET_PROGRESS` | `lore_file_reset_progress_event_data_t` | Emitted periodically during file reset with progress counts |
/// | `LORE_EVENT_FILE_RESET_END` | `lore_file_reset_end_event_data_t` | Emitted when reset completes |
/// | `LORE_EVENT_FILE_RESET_FILE` | `lore_file_reset_file_event_data_t` | Emitted for each file that was reset |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted during file realization |
/// | `LORE_EVENT_REVISION_SYNC_FILE` | `lore_revision_sync_file_event_data_t` | Emitted for each file materialized |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted for each path excluded by filters |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_reset(
    globals: &LoreGlobalArgs,
    args: &LoreFileResetArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_reset`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops while it resolves `revision`, reads the layers it resets paths in and looks for a file of
/// the revision in place of a layer's mount, reads the staged changes below the paths and lists the
/// staged links, before it puts back a staged link change below them, before each move marked with
/// `lore_file_dirty_move` it puts back, before each path, layer, directory entry and file it
/// resets, between two fragments of a file it writes, and once it has walked the paths. Stopped
/// there, it stores no staged changes: the staged changes and dirty marks of the instance and of
/// its layers stay as they were, but for the staged link changes it put back, which it stores
/// before it walks. The working tree can be part reset: files it wrote hold what the revision
/// holds, entries it deleted and moves it put back stay so, and other files hold what they held. A
/// file of several fragments whose write it stopped keeps what it held, or, with direct write, is
/// left part written. The `LORE_EVENT_FILE_RESET_FILE` events it sent can name files it did not
/// write, and a reset to the current revision can leave modified-time records for the files it
/// wrote, whose storing after the cancel takes a time that grows with those files and can include a
/// short wait for the file system's clock. The files in flight finish first, and each directory
/// whose removal it had started, such as an untracked one a purge removes, is removed to its end,
/// so those files and the size of those directories bound the time from the cancel to
/// `LORE_EVENT_COMPLETE`. It takes no cancel while it puts back staged link changes, which the link
/// changes bound, nor once it has walked the paths: it stores the staged changes of the instance
/// and of each layer, which the staged changes it changed and the layers bound. Events sent before
/// the cancel are still delivered. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_RESET_BEGIN` | `lore_file_reset_begin_event_data_t` | Emitted when reset starts, includes path count |
/// | `LORE_EVENT_FILE_RESET_PROGRESS` | `lore_file_reset_progress_event_data_t` | Emitted periodically during file reset with progress counts |
/// | `LORE_EVENT_FILE_RESET_END` | `lore_file_reset_end_event_data_t` | Emitted when reset completes |
/// | `LORE_EVENT_FILE_RESET_FILE` | `lore_file_reset_file_event_data_t` | Emitted for each file that was reset |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted during file realization |
/// | `LORE_EVENT_REVISION_SYNC_FILE` | `lore_revision_sync_file_event_data_t` | Emitted for each file materialized |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted for each path excluded by filters |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_reset_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileResetArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileResetToLastMergedArgs = crate::file::LoreFileResetToLastMergedArgs;

/// Reset files to their state at the last merged revision.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops while it looks up `branch`, before each path it resolves the last merge for and each
/// revision of the history it walks back from that path to the branch point, while it looks for a
/// file of the revision it resets a path to in place of a layer's mount and reads the staged
/// changes below the paths, before each move marked with `lore_file_dirty_move` it puts back,
/// before each path, directory entry and file it resets, between two fragments of a file it writes,
/// and once it has walked the paths. Stopped there, it stores no staged changes: the staged changes
/// and dirty marks of the instance stay as they were. The working tree can be part reset: files it
/// wrote hold what the revision holds, entries it deleted and moves it put back stay so, and other
/// files hold what they held. A file of several fragments whose write it stopped keeps what it
/// held, or, with direct write, is left part written. The `LORE_EVENT_FILE_RESET_FILE` events it
/// sent can name files it did not write. The files in flight finish first, and each directory whose
/// removal it had started, such as an untracked one a purge removes, is removed to its end, so
/// those files and the size of those directories bound the time from the cancel to
/// `LORE_EVENT_COMPLETE`. Once it has walked the paths it takes no cancel: it stores the staged
/// changes, which the staged changes it changed bound. Events sent before the cancel are still
/// delivered. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_RESET_BEGIN` | `lore_file_reset_begin_event_data_t` | Emitted when reset starts |
/// | `LORE_EVENT_FILE_RESET_PROGRESS` | `lore_file_reset_progress_event_data_t` | Emitted periodically during file reset |
/// | `LORE_EVENT_FILE_RESET_END` | `lore_file_reset_end_event_data_t` | Emitted when reset completes |
/// | `LORE_EVENT_FILE_RESET_FILE` | `lore_file_reset_file_event_data_t` | Emitted for each file that was reset |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted during file realization |
/// | `LORE_EVENT_REVISION_SYNC_FILE` | `lore_revision_sync_file_event_data_t` | Emitted for each file materialized |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_reset_to_last_merged(
    globals: &LoreGlobalArgs,
    args: &LoreFileResetToLastMergedArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_reset_to_last_merged`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops while it looks up `branch`, before each path it resolves the last merge for and each
/// revision of the history it walks back from that path to the branch point, while it looks for a
/// file of the revision it resets a path to in place of a layer's mount and reads the staged
/// changes below the paths, before each move marked with `lore_file_dirty_move` it puts back,
/// before each path, directory entry and file it resets, between two fragments of a file it writes,
/// and once it has walked the paths. Stopped there, it stores no staged changes: the staged changes
/// and dirty marks of the instance stay as they were. The working tree can be part reset: files it
/// wrote hold what the revision holds, entries it deleted and moves it put back stay so, and other
/// files hold what they held. A file of several fragments whose write it stopped keeps what it
/// held, or, with direct write, is left part written. The `LORE_EVENT_FILE_RESET_FILE` events it
/// sent can name files it did not write. The files in flight finish first, and each directory whose
/// removal it had started, such as an untracked one a purge removes, is removed to its end, so
/// those files and the size of those directories bound the time from the cancel to
/// `LORE_EVENT_COMPLETE`. Once it has walked the paths it takes no cancel: it stores the staged
/// changes, which the staged changes it changed bound. Events sent before the cancel are still
/// delivered. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_RESET_BEGIN` | `lore_file_reset_begin_event_data_t` | Emitted when reset starts |
/// | `LORE_EVENT_FILE_RESET_PROGRESS` | `lore_file_reset_progress_event_data_t` | Emitted periodically during file reset |
/// | `LORE_EVENT_FILE_RESET_END` | `lore_file_reset_end_event_data_t` | Emitted when reset completes |
/// | `LORE_EVENT_FILE_RESET_FILE` | `lore_file_reset_file_event_data_t` | Emitted for each file that was reset |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted during file realization |
/// | `LORE_EVENT_REVISION_SYNC_FILE` | `lore_revision_sync_file_event_data_t` | Emitted for each file materialized |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_reset_to_last_merged_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileResetToLastMergedArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileStageArgs = crate::file::LoreFileStageArgs;

/// Stage files for the next commit.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops before each path it resolves, each path and layer it walks and each directory a walk
/// lists, and once its walks end. Stopped there, it stages nothing: the staged changes and dirty
/// marks of the instance and of its layers stay as they were, and the `LORE_EVENT_FILE_STAGE_FILE`
/// events it sent name changes it did not store. A stage with `case_change` can leave the spellings
/// it merged or renamed on disk as they are, and the call can leave modified-time records for files
/// it found holding the current revision's content. The directories in flight finish first, which
/// bounds the time from the cancel to `LORE_EVENT_COMPLETE`. Once its walks end it takes no cancel:
/// it settles the links the walks changed and stores the staged changes of the instance and of each
/// layer, which the links settled, the staged changes it changed and the layers bound. Events sent
/// before the cancel are still delivered. On a virtual instance the call does not take a cancel
/// yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_STAGE_BEGIN` | `lore_file_stage_begin_event_data_t` | Emitted when staging begins, includes path count |
/// | `LORE_EVENT_FILE_STAGE_PROGRESS` | `lore_file_stage_progress_event_data_t` | Emitted periodically during staging with file counts |
/// | `LORE_EVENT_FILE_STAGE_END` | `lore_file_stage_end_event_data_t` | Emitted when staging completes |
/// | `LORE_EVENT_FILE_STAGE_REVISION` | `lore_file_stage_revision_event_data_t` | Emitted with the resulting staged revision |
/// | `LORE_EVENT_FILE_STAGE_FILE` | `lore_file_stage_file_event_data_t` | Emitted for each file staged or staged for deletion |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted for each path excluded by filters |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_stage(
    globals: &LoreGlobalArgs,
    args: &LoreFileStageArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_stage`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops before each path it resolves, each path and layer it walks and each directory a walk
/// lists, and once its walks end. Stopped there, it stages nothing: the staged changes and dirty
/// marks of the instance and of its layers stay as they were, and the `LORE_EVENT_FILE_STAGE_FILE`
/// events it sent name changes it did not store. A stage with `case_change` can leave the spellings
/// it merged or renamed on disk as they are, and the call can leave modified-time records for files
/// it found holding the current revision's content. The directories in flight finish first, which
/// bounds the time from the cancel to `LORE_EVENT_COMPLETE`. Once its walks end it takes no cancel:
/// it settles the links the walks changed and stores the staged changes of the instance and of each
/// layer, which the links settled, the staged changes it changed and the layers bound. Events sent
/// before the cancel are still delivered. On a virtual instance the call does not take a cancel
/// yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_STAGE_BEGIN` | `lore_file_stage_begin_event_data_t` | Emitted when staging begins, includes path count |
/// | `LORE_EVENT_FILE_STAGE_PROGRESS` | `lore_file_stage_progress_event_data_t` | Emitted periodically during staging with file counts |
/// | `LORE_EVENT_FILE_STAGE_END` | `lore_file_stage_end_event_data_t` | Emitted when staging completes |
/// | `LORE_EVENT_FILE_STAGE_REVISION` | `lore_file_stage_revision_event_data_t` | Emitted with the resulting staged revision |
/// | `LORE_EVENT_FILE_STAGE_FILE` | `lore_file_stage_file_event_data_t` | Emitted for each file staged or staged for deletion |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted for each path excluded by filters |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_stage_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileStageArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileStageMergeArgs = crate::file::LoreFileStageMergeArgs;

/// Stage files for a merge commit, recording resolved merge content.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the three-way diff of each path it stages, the search for the common ancestor of the
/// merge included, and once before it stores the staged changes. Stopped there, it stages nothing:
/// the staged changes stay as they were, and the `LORE_EVENT_FILE_STAGE_FILE` events it sent name
/// changes it did not store. The path in flight finishes first, which bounds the time from the
/// cancel to `LORE_EVENT_COMPLETE`. Storing the staged changes takes no cancel, and the staged
/// changes bound it. Events sent before the cancel are still delivered. On a virtual instance the
/// call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_STAGE_BEGIN` | `lore_file_stage_begin_event_data_t` | Emitted when merge-staging begins |
/// | `LORE_EVENT_FILE_STAGE_PROGRESS` | `lore_file_stage_progress_event_data_t` | Emitted periodically during merge-staging |
/// | `LORE_EVENT_FILE_STAGE_REVISION` | `lore_file_stage_revision_event_data_t` | Emitted with the resulting staged revision |
/// | `LORE_EVENT_FILE_STAGE_FILE` | `lore_file_stage_file_event_data_t` | Emitted for each file staged |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_stage_merge(
    globals: &LoreGlobalArgs,
    args: &LoreFileStageMergeArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_stage_merge`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the three-way diff of each path it stages, the search for the common ancestor of the
/// merge included, and once before it stores the staged changes. Stopped there, it stages nothing:
/// the staged changes stay as they were, and the `LORE_EVENT_FILE_STAGE_FILE` events it sent name
/// changes it did not store. The path in flight finishes first, which bounds the time from the
/// cancel to `LORE_EVENT_COMPLETE`. Storing the staged changes takes no cancel, and the staged
/// changes bound it. Events sent before the cancel are still delivered. On a virtual instance the
/// call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_STAGE_BEGIN` | `lore_file_stage_begin_event_data_t` | Emitted when merge-staging begins |
/// | `LORE_EVENT_FILE_STAGE_PROGRESS` | `lore_file_stage_progress_event_data_t` | Emitted periodically during merge-staging |
/// | `LORE_EVENT_FILE_STAGE_REVISION` | `lore_file_stage_revision_event_data_t` | Emitted with the resulting staged revision |
/// | `LORE_EVENT_FILE_STAGE_FILE` | `lore_file_stage_file_event_data_t` | Emitted for each file staged |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_stage_merge_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileStageMergeArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileStageMoveArgs = crate::file::LoreFileStageMoveArgs;

/// Stage a file move (rename) operation for commit.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops once it has marked the move, before it stores it. Stopped there, it stages nothing: the
/// staged changes and dirty marks of the instance stay as they were. Marking the move, which grows
/// with what a moved directory holds, bounds the time from the cancel to `LORE_EVENT_COMPLETE`.
/// From there it takes no cancel: it stores the staged changes, which the staged changes it changed
/// bound. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_STAGE_BEGIN` | `lore_file_stage_begin_event_data_t` | Emitted when move staging begins |
/// | `LORE_EVENT_FILE_STAGE_END` | `lore_file_stage_end_event_data_t` | Emitted when move staging completes |
/// | `LORE_EVENT_FILE_STAGE_REVISION` | `lore_file_stage_revision_event_data_t` | Emitted with the resulting staged revision |
/// | `LORE_EVENT_FILE_STAGE_FILE` | `lore_file_stage_file_event_data_t` | Emitted for each file staged (deletion of original and new path) |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_stage_move(
    globals: &LoreGlobalArgs,
    args: &LoreFileStageMoveArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_stage_move`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops once it has marked the move, before it stores it. Stopped there, it stages nothing: the
/// staged changes and dirty marks of the instance stay as they were. Marking the move, which grows
/// with what a moved directory holds, bounds the time from the cancel to `LORE_EVENT_COMPLETE`.
/// From there it takes no cancel: it stores the staged changes, which the staged changes it changed
/// bound. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_STAGE_BEGIN` | `lore_file_stage_begin_event_data_t` | Emitted when move staging begins |
/// | `LORE_EVENT_FILE_STAGE_END` | `lore_file_stage_end_event_data_t` | Emitted when move staging completes |
/// | `LORE_EVENT_FILE_STAGE_REVISION` | `lore_file_stage_revision_event_data_t` | Emitted with the resulting staged revision |
/// | `LORE_EVENT_FILE_STAGE_FILE` | `lore_file_stage_file_event_data_t` | Emitted for each file staged (deletion of original and new path) |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_stage_move_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileStageMoveArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileDirtyArgs = crate::file::LoreFileDirtyArgs;

/// Mark files as dirty in the staged state without staging their content.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops before each path and each layer it marks and each directory it walks, before it stores a
/// layer's marks, and once it has marked every path. Stopped there, it marks and clears nothing in
/// the instance or a layer it had not stored: the instance's marks are stored after every layer's,
/// so a stop can leave the marks of the layers stored before it. The directories in flight finish
/// first, which bounds the time from the cancel to `LORE_EVENT_COMPLETE`. Storing the marks of a
/// layer, and those of the instance, takes no cancel, and the staged changes it changed bound each.
/// On a virtual instance the call does not take a cancel yet.
///
/// Action is determined by checking filesystem existence and current revision state
/// (modify, add, delete, or revert-add). Respects ignore and view filters. With `check_dirty`, a
/// file the current revision holds is marked modified only where its name as the file system spells
/// it differs from the name Lore holds for it, a rename marked with `lore dirty move` included, its
/// size or its mode from that revision, or its modified time from its modified-time record, and a
/// file that matches has its dirty mark cleared, unless it is staged or marked moved, or lies in a
/// folder of a linked repository that another link also mounts.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_PATH_IGNORE` | `lore_path_ignore_event_data_t` | Emitted for each input path that could not be resolved to a repository-relative path |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted for each path excluded by view or ignore filters |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_dirty(
    globals: &LoreGlobalArgs,
    args: &LoreFileDirtyArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_dirty`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops before each path and each layer it marks and each directory it walks, before it stores a
/// layer's marks, and once it has marked every path. Stopped there, it marks and clears nothing in
/// the instance or a layer it had not stored: the instance's marks are stored after every layer's,
/// so a stop can leave the marks of the layers stored before it. The directories in flight finish
/// first, which bounds the time from the cancel to `LORE_EVENT_COMPLETE`. Storing the marks of a
/// layer, and those of the instance, takes no cancel, and the staged changes it changed bound each.
/// On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_PATH_IGNORE` | `lore_path_ignore_event_data_t` | Emitted for each input path that could not be resolved to a repository-relative path |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted for each path excluded by view or ignore filters |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_dirty_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileDirtyArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileDirtyMoveArgs = crate::file::LoreFileDirtyMoveArgs;

/// Mark a file as dirty-moved from one path to another in the staged state.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops once it has marked the move, before it stores it. Stopped there, it marks nothing: the
/// staged changes and dirty marks of the instance stay as they were. Marking the move, which grows
/// with what a moved directory holds, bounds the time from the cancel to `LORE_EVENT_COMPLETE`.
/// From there it takes no cancel: it stores the staged changes, which the staged changes it changed
/// bound. On a virtual instance the call does not take a cancel yet.
///
/// Updates the source node's parent/name and flags it with `DirtyMove`, propagating
/// `Dirty` to both the old and new parent directories. For directories, the move
/// is propagated recursively to children. The destination path then names the moved
/// node. A node the destination held is marked deleted, at the destination, or at its
/// committed path where a dirty move had put it at the destination; one holding a staged
/// change is staged for deletion. A destination that is a link's mount fails with
/// `NotSupported`. A move onto a directory a dirty move put there whose committed directory
/// now lies inside it, or onto a node one put there whose committed directory is gone, or onto
/// a directory only marked added holding a node whose committed path another unstaged node
/// holds, fails with an internal error, the staged state unchanged; `lore_file_stage_move`
/// takes such a move. No filesystem access is performed.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// Emitted only where the node the destination held holds a staged change:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_STAGE_BEGIN` | `lore_file_stage_begin_event_data_t` | Emitted when the staging of its deletion begins |
/// | `LORE_EVENT_FILE_STAGE_FILE` | `lore_file_stage_file_event_data_t` | Emitted for each file of it staged for deletion |
/// | `LORE_EVENT_FILE_STAGE_END` | `lore_file_stage_end_event_data_t` | Emitted when the staging of its deletion completes |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_dirty_move(
    globals: &LoreGlobalArgs,
    args: &LoreFileDirtyMoveArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_dirty_move`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops once it has marked the move, before it stores it. Stopped there, it marks nothing: the
/// staged changes and dirty marks of the instance stay as they were. Marking the move, which grows
/// with what a moved directory holds, bounds the time from the cancel to `LORE_EVENT_COMPLETE`.
/// From there it takes no cancel: it stores the staged changes, which the staged changes it changed
/// bound. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// Emitted only where the node the destination held holds a staged change:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_STAGE_BEGIN` | `lore_file_stage_begin_event_data_t` | Emitted when the staging of its deletion begins |
/// | `LORE_EVENT_FILE_STAGE_FILE` | `lore_file_stage_file_event_data_t` | Emitted for each file of it staged for deletion |
/// | `LORE_EVENT_FILE_STAGE_END` | `lore_file_stage_end_event_data_t` | Emitted when the staging of its deletion completes |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_dirty_move_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileDirtyMoveArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileDirtyCopyArgs = crate::file::LoreFileDirtyCopyArgs;

/// Mark a file as dirty-copied from one path to another in the staged state.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops once it has marked the copy, before it stores it. Stopped there, it marks nothing: the
/// staged changes and dirty marks of the instance stay as they were. From there it takes no cancel:
/// it stores the staged changes, which the staged changes it changed bound. On a virtual instance
/// the call does not take a cancel yet.
///
/// Creates a new destination node flagged `DirtyCopy`; the source node is unchanged.
/// No filesystem access is performed.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_dirty_copy(
    globals: &LoreGlobalArgs,
    args: &LoreFileDirtyCopyArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_dirty_copy`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops once it has marked the copy, before it stores it. Stopped there, it marks nothing: the
/// staged changes and dirty marks of the instance stay as they were. From there it takes no cancel:
/// it stores the staged changes, which the staged changes it changed bound. On a virtual instance
/// the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_dirty_copy_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileDirtyCopyArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileUnstageArgs = crate::file::LoreFileUnstageArgs;

/// Remove files from the staging area without discarding local changes.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops before each path and each layer it unstages, before each directory it walks, just before
/// it puts back the first staged link change of the instance or of a layer, and once its walk of
/// the instance or of a layer ends. Stopped there, it stores nothing for the instance or for the
/// layer it was unstaging: their staged changes stay as they were. The instance is unstaged before
/// its layers, so a stop at a layer leaves what the call stored for the instance and for the layers
/// before it. Putting a staged link change back removes the link's files from its mount for a
/// staged link add, and puts the link's content back at its mount as the current revision holds it
/// for any other link change. From just before it puts back the first, the call takes no cancel
/// until it has stored the staged changes of the instance or layer that holds the link: until then
/// the mount and the staged changes disagree. That stretch grows with the paths and directories
/// still to unstage, the files each link change writes or removes at its mount, the links settled
/// and the staged changes it changed, and bounds the time from the cancel to `LORE_EVENT_COMPLETE`.
/// An unstage with no link change takes no cancel from the end of its walk until it has stored the
/// staged changes. Events sent before the cancel are still delivered. On a virtual instance the
/// call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_UNSTAGE_BEGIN` | `lore_file_unstage_begin_event_data_t` | Emitted when unstage begins, includes path count |
/// | `LORE_EVENT_FILE_UNSTAGE_PROGRESS` | `lore_file_unstage_progress_event_data_t` | Emitted periodically during unstaging |
/// | `LORE_EVENT_FILE_UNSTAGE_END` | `lore_file_unstage_end_event_data_t` | Emitted when unstaging completes |
/// | `LORE_EVENT_FILE_UNSTAGE_REVISION` | `lore_file_unstage_revision_event_data_t` | Emitted with the resulting staged revision |
/// | `LORE_EVENT_FILE_UNSTAGE_FILE` | `lore_file_unstage_file_event_data_t` | Emitted for each file that was unstaged |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_unstage(
    globals: &LoreGlobalArgs,
    args: &LoreFileUnstageArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_unstage`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops before each path and each layer it unstages, before each directory it walks, just before
/// it puts back the first staged link change of the instance or of a layer, and once its walk of
/// the instance or of a layer ends. Stopped there, it stores nothing for the instance or for the
/// layer it was unstaging: their staged changes stay as they were. The instance is unstaged before
/// its layers, so a stop at a layer leaves what the call stored for the instance and for the layers
/// before it. Putting a staged link change back removes the link's files from its mount for a
/// staged link add, and puts the link's content back at its mount as the current revision holds it
/// for any other link change. From just before it puts back the first, the call takes no cancel
/// until it has stored the staged changes of the instance or layer that holds the link: until then
/// the mount and the staged changes disagree. That stretch grows with the paths and directories
/// still to unstage, the files each link change writes or removes at its mount, the links settled
/// and the staged changes it changed, and bounds the time from the cancel to `LORE_EVENT_COMPLETE`.
/// An unstage with no link change takes no cancel from the end of its walk until it has stored the
/// staged changes. Events sent before the cancel are still delivered. On a virtual instance the
/// call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_UNSTAGE_BEGIN` | `lore_file_unstage_begin_event_data_t` | Emitted when unstage begins, includes path count |
/// | `LORE_EVENT_FILE_UNSTAGE_PROGRESS` | `lore_file_unstage_progress_event_data_t` | Emitted periodically during unstaging |
/// | `LORE_EVENT_FILE_UNSTAGE_END` | `lore_file_unstage_end_event_data_t` | Emitted when unstaging completes |
/// | `LORE_EVENT_FILE_UNSTAGE_REVISION` | `lore_file_unstage_revision_event_data_t` | Emitted with the resulting staged revision |
/// | `LORE_EVENT_FILE_UNSTAGE_FILE` | `lore_file_unstage_file_event_data_t` | Emitted for each file that was unstaged |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_unstage_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileUnstageArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileWriteArgs = crate::file::LoreFileWriteArgs;

/// Write binary content to a file in the repository.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops while it resolves `revision`, before it writes, and between two fragments of a file of
/// several fragments. Stopped there, it leaves `output` as it was and sends no
/// `LORE_EVENT_FILE_WRITE`, but for a file of several fragments written with direct write, which is
/// left part written at `output`. A file of one fragment is written whole once its write starts.
/// The fragments in flight finish first, which bounds the time from the cancel to
/// `LORE_EVENT_COMPLETE`. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_WRITE` | `lore_file_write_event_data_t` | Emitted when the file has been successfully written to the repository |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_write(
    globals: &LoreGlobalArgs,
    args: &LoreFileWriteArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_write`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops while it resolves `revision`, before it writes, and between two fragments of a file of
/// several fragments. Stopped there, it leaves `output` as it was and sends no
/// `LORE_EVENT_FILE_WRITE`, but for a file of several fragments written with direct write, which is
/// left part written at `output`. A file of one fragment is written whole once its write starts.
/// The fragments in flight finish first, which bounds the time from the cancel to
/// `LORE_EVENT_COMPLETE`. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_WRITE` | `lore_file_write_event_data_t` | Emitted when the file has been successfully written to the repository |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_write_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileWriteArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileObliterateArgs = crate::file::LoreFileObliterateArgs;

/// Permanently remove a file and all its history from the repository.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_OBLITERATE` | `lore_file_obliterate_event_data_t` | Emitted for each file permanently removed from repository history |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_obliterate(
    globals: &LoreGlobalArgs,
    args: &LoreFileObliterateArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_obliterate`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_OBLITERATE` | `lore_file_obliterate_event_data_t` | Emitted for each file permanently removed from repository history |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_obliterate_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileObliterateArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileDumpArgs = crate::file::LoreFileDumpArgs;

/// Retrieve the binary content of a file at a specific revision.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_DUMP` | `lore_file_dump_event_data_t` | Emitted with binary content of the requested file |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_dump(
    globals: &LoreGlobalArgs,
    args: &LoreFileDumpArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_dump`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## File Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_DUMP` | `lore_file_dump_event_data_t` | Emitted with binary content of the requested file |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_dump_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileDumpArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileDependencyAddArgs = crate::dependency::LoreFileDependencyAddArgs;

/// Adds dependency relationships between files.
///
/// This call does not take a cancel yet.
///
/// Fails with error code 9 (not supported) when a path is inside a link, and changes nothing.
///
/// # Events
///
/// ## Standard Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Dependency Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_DEPENDENCY_ADD_BEGIN` | `lore_file_dependency_add_begin_event_data_t` | Start of operation |
/// | `LORE_EVENT_FILE_DEPENDENCY_ADD_ENTRY` | `lore_file_dependency_add_entry_event_data_t` | Each dependency added |
/// | `LORE_EVENT_FILE_DEPENDENCY_ADD_END` | `lore_file_dependency_add_end_event_data_t` | Operation complete |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_dependency_add(
    globals: &LoreGlobalArgs,
    args: &LoreFileDependencyAddArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_dependency_add`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// ## Standard Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Dependency Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_DEPENDENCY_ADD_BEGIN` | `lore_file_dependency_add_begin_event_data_t` | Start of operation |
/// | `LORE_EVENT_FILE_DEPENDENCY_ADD_ENTRY` | `lore_file_dependency_add_entry_event_data_t` | Each dependency added |
/// | `LORE_EVENT_FILE_DEPENDENCY_ADD_END` | `lore_file_dependency_add_end_event_data_t` | Operation complete |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_dependency_add_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileDependencyAddArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileDependencyRemoveArgs = crate::dependency::LoreFileDependencyRemoveArgs;

/// Removes dependency relationships between files.
///
/// This call does not take a cancel yet.
///
/// Fails with error code 9 (not supported) when a path is inside a link, and changes nothing.
///
/// # Events
///
/// ## Standard Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Dependency Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_DEPENDENCY_REMOVE_BEGIN` | `lore_file_dependency_remove_begin_event_data_t` | Start of operation |
/// | `LORE_EVENT_FILE_DEPENDENCY_REMOVE_ENTRY` | `lore_file_dependency_remove_entry_event_data_t` | Each dependency removed |
/// | `LORE_EVENT_FILE_DEPENDENCY_REMOVE_END` | `lore_file_dependency_remove_end_event_data_t` | Operation complete |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_dependency_remove(
    globals: &LoreGlobalArgs,
    args: &LoreFileDependencyRemoveArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_dependency_remove`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// ## Standard Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Dependency Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_DEPENDENCY_REMOVE_BEGIN` | `lore_file_dependency_remove_begin_event_data_t` | Start of operation |
/// | `LORE_EVENT_FILE_DEPENDENCY_REMOVE_ENTRY` | `lore_file_dependency_remove_entry_event_data_t` | Each dependency removed |
/// | `LORE_EVENT_FILE_DEPENDENCY_REMOVE_END` | `lore_file_dependency_remove_end_event_data_t` | Operation complete |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_dependency_remove_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileDependencyRemoveArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreFileDependencyListArgs = crate::dependency::LoreFileDependencyListArgs;

/// Queries dependency information for files.
///
/// This call does not take a cancel yet.
///
/// Fails with error code 9 (not supported) when a path is inside a link.
///
/// # Events
///
/// ## Standard Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Dependency Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_DEPENDENCY_LIST_BEGIN` | `lore_file_dependency_list_begin_event_data_t` | Start of listing |
/// | `LORE_EVENT_FILE_DEPENDENCY_LIST_FILE` | `lore_file_dependency_list_file_event_data_t` | Start of entries for one file |
/// | `LORE_EVENT_FILE_DEPENDENCY_LIST_ENTRY` | `lore_file_dependency_list_entry_event_data_t` | One dependency entry |
/// | `LORE_EVENT_FILE_DEPENDENCY_LIST_FILE_END` | `lore_file_dependency_list_file_end_event_data_t` | End of entries for one file |
/// | `LORE_EVENT_FILE_DEPENDENCY_LIST_END` | `lore_file_dependency_list_end_event_data_t` | End of listing |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_dependency_list(
    globals: &LoreGlobalArgs,
    args: &LoreFileDependencyListArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_file_dependency_list`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// ## Standard Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Dependency Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_FILE_DEPENDENCY_LIST_BEGIN` | `lore_file_dependency_list_begin_event_data_t` | Start of listing |
/// | `LORE_EVENT_FILE_DEPENDENCY_LIST_FILE` | `lore_file_dependency_list_file_event_data_t` | Start of entries for one file |
/// | `LORE_EVENT_FILE_DEPENDENCY_LIST_ENTRY` | `lore_file_dependency_list_entry_event_data_t` | One dependency entry |
/// | `LORE_EVENT_FILE_DEPENDENCY_LIST_FILE_END` | `lore_file_dependency_list_file_end_event_data_t` | End of entries for one file |
/// | `LORE_EVENT_FILE_DEPENDENCY_LIST_END` | `lore_file_dependency_list_end_event_data_t` | End of listing |
#[unsafe(no_mangle)]
pub extern "C" fn lore_file_dependency_list_async(
    globals: &LoreGlobalArgs,
    args: &LoreFileDependencyListArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreLockFileAcquireArgs = crate::lock::LoreLockFileAcquireArgs;

/// Acquire exclusive locks on one or more files in the repository.
///
/// Unless the acquisition is forced, a path that the instance's view leaves out, or that an ignore
/// rule names and the instance's revision doesn't hold, is left out: the call takes and moves no
/// lock on it, reports it through `LORE_EVENT_FILTER_EXCLUDE`, and processes the other paths as if
/// it weren't named. Where the server doesn't serve causal locks, and in a dry run that names
/// paths, the staged tree decides in place of the revision.
///
/// Where the server serves causal locks, each path is followed through its links to the repository
/// that owns its file, and the repositories are taken one after another, each in its own
/// transactions. A repository's files go in one transaction, or, past the server's cap on the files
/// of one transaction, in consecutive parts of that cap, each confirmed before the next opens. By
/// default a file the server denies cancels its part, which takes no lock, and a part that leaves
/// any file not acquired stops the call, unless a move with no paths found the file's lock gone
/// from `branch_from`; with `partial` set to `1`, each part takes the locks the server grants, and
/// every part runs. A part that fails without deciding its files stops the call either way. Nothing
/// a confirmed part took is released. A file behind a link that doesn't follow the branch, and a
/// path the instance's revision doesn't hold, are denied by the call itself: without `partial`,
/// before any part opens, every other file being reported as never opened. The call fails with the
/// code of the failure that stopped it, or else with the code of its first denial in the order it
/// takes files: `LORE_ERROR_CODE_LOCK_CHAIN_BEHIND`, `LORE_ERROR_CODE_LOCK_CONTENTION`, also for a
/// grant whose lock the confirm didn't take, `LORE_ERROR_CODE_LOCK_INDETERMINATE`,
/// `LORE_ERROR_CODE_FILE_NOT_FOUND` for a file not in the branch, or
/// `LORE_ERROR_CODE_INVALID_ARGUMENTS` for a file that isn't unmergeable. Each other denial is
/// logged. A lock granted under advisory chain enforcement that strict enforcement would deny is
/// logged as a warning. Where the server doesn't serve causal locks, the call uses the original
/// lock service and logs a warning that the locks it takes have no causal protection.
///
/// With `branch_from`, each lock that branch holds for the caller on a named file moves to `branch`
/// as its part confirms, and stays with `branch_from` where the part doesn't take it: no other
/// branch can take the lock in between. A named file it holds no lock on is acquired as any other.
/// With no paths, every lock it holds for the caller in the repository moves, those in linked
/// repositories left out, and one on a file the instance's revision doesn't hold is a denial, which
/// names the file by its ID. The call then takes no new lock, whoever `owner` names: a lock that
/// leaves `branch_from` before it moves is reported as not acquired, with
/// `LORE_LOCK_FILE_NOT_ACQUIRED_REASON_NOT_MOVED`, and fails the call with
/// `LORE_ERROR_CODE_LOCK_CONTENTION`, and the others move. A lock that moved is reported as
/// acquired, and a file whose edit `branch_from` keeps, where neither the file's chain latest nor
/// `branch` holds it, is logged as a warning. The call fails with
/// `LORE_ERROR_CODE_INVALID_ARGUMENTS` where `branch_from` is `branch` or in another scope, or
/// where the server doesn't serve causal locks. A dry run that names paths checks neither the
/// scopes nor the server.
///
/// A call that fails because the server answers that its lock store is unavailable completes with
/// `LORE_ERROR_CODE_UNAVAILABLE`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for the connection to the remote to
/// be established, and, through the causal lock service, while it resolves the paths, while it asks
/// for the scopes of the branches of a move, while it connects to the lock service of a repository,
/// while it waits to open a part again after the remote asked it to slow down, and while it opens a
/// part, sends its files to the server and reads their results: it then ends that part without
/// confirming it, which takes no lock, and keeps what earlier parts took. Once it confirms a part,
/// it runs until that part's outcome is known, reading what the confirm took from the server's lock
/// status where the confirm fails or its answer doesn't arrive; where that part was the last, no
/// work is left to stop, and the call completes with its own status. Through the original lock
/// service, it stops while a request waits to be sent again after the remote asked it to slow down,
/// and, after its connection dropped or the server's lock store was unavailable, while it waits for
/// another call's reconnect or between two attempts to connect. Where the first attempt connects, a
/// request with attempts left is sent again without a check for the cancel. Where a request fails,
/// the call asks the remote to release the locks its other requests took, keeping those held before
/// the call, and a lock whose request's answer didn't arrive or said the lock store was
/// unavailable, to the end of that release, up to the reconnects and the retries of a throttled
/// request the client makes. Where that release fails in part or whole, the call still fails with
/// the failure that stopped it, `LORE_ERROR_CODE_CANCELLED` after a cancel, and reports each lock
/// that release didn't release not acquired, as unknown, since it may remain held. The call changes
/// nothing on the instance.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Lock Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOCK_FILE_ACQUIRE_BEGIN` | `lore_lock_file_acquire_begin_event_data_t` | Starts a group of `count` acquire entries. `ignored` is `1` for locks already owned |
/// | `LORE_EVENT_LOCK_FILE_ACQUIRE` | `lore_lock_file_acquire_event_data_t` | Reports a newly locked or already-owned path, or a planned acquisition in a dry run |
/// | `LORE_EVENT_LOCK_FILE_NOT_ACQUIRED` | `lore_lock_file_not_acquired_event_data_t` | Reports a file whose lock the causal lock service didn't take, or whose lock is unknown after a confirm that failed, or, through the original lock service, a lock the call took that its release didn't release, with its reason and error code |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted for each path left out; `reason` says which filter does |
///
/// Through the causal lock service, once the paths are resolved, each file named, but one left out,
/// gets one event: `LORE_EVENT_LOCK_FILE_ACQUIRE`, in a group whose `ignored` is `0` for an
/// acquired lock and `1` for one the branch already held, or `LORE_EVENT_LOCK_FILE_NOT_ACQUIRED`.
///
/// Through the original lock service, if some batches succeed and others fail, Lore can emit
/// `LORE_EVENT_LOCK_FILE_RELEASE_BEGIN` and `LORE_EVENT_LOCK_FILE_RELEASE` while attempting to
/// release locks, and `LORE_EVENT_LOCK_FILE_NOT_ACQUIRED`, with reason unknown, for each lock that
/// release didn't release.
#[unsafe(no_mangle)]
pub extern "C" fn lore_lock_file_acquire(
    globals: &LoreGlobalArgs,
    args: &LoreLockFileAcquireArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_lock_file_acquire`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for the connection to the remote to
/// be established, and, through the causal lock service, while it resolves the paths, while it asks
/// for the scopes of the branches of a move, while it connects to the lock service of a repository,
/// while it waits to open a part again after the remote asked it to slow down, and while it opens a
/// part, sends its files to the server and reads their results: it then ends that part without
/// confirming it, which takes no lock, and keeps what earlier parts took. Once it confirms a part,
/// it runs until that part's outcome is known, reading what the confirm took from the server's lock
/// status where the confirm fails or its answer doesn't arrive; where that part was the last, no
/// work is left to stop, and the call completes with its own status. Through the original lock
/// service, it stops while a request waits to be sent again after the remote asked it to slow down,
/// and, after its connection dropped or the server's lock store was unavailable, while it waits for
/// another call's reconnect or between two attempts to connect. Where the first attempt connects, a
/// request with attempts left is sent again without a check for the cancel. Where a request fails,
/// the call asks the remote to release the locks its other requests took, keeping those held before
/// the call, and a lock whose request's answer didn't arrive or said the lock store was
/// unavailable, to the end of that release, up to the reconnects and the retries of a throttled
/// request the client makes. Where that release fails in part or whole, the call still fails with
/// the failure that stopped it, `LORE_ERROR_CODE_CANCELLED` after a cancel, and reports each lock
/// that release didn't release not acquired, as unknown, since it may remain held. The call changes
/// nothing on the instance.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Lock Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOCK_FILE_ACQUIRE_BEGIN` | `lore_lock_file_acquire_begin_event_data_t` | Starts a group of `count` acquire entries. `ignored` is `1` for locks already owned |
/// | `LORE_EVENT_LOCK_FILE_ACQUIRE` | `lore_lock_file_acquire_event_data_t` | Reports a newly locked or already-owned path, or a planned acquisition in a dry run |
/// | `LORE_EVENT_LOCK_FILE_NOT_ACQUIRED` | `lore_lock_file_not_acquired_event_data_t` | Reports a file whose lock the causal lock service didn't take, or whose lock is unknown after a confirm that failed, or, through the original lock service, a lock the call took that its release didn't release, with its reason and error code |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted for each path left out; `reason` says which filter does |
///
/// Through the causal lock service, once the paths are resolved, each file named, but one left out,
/// gets one event: `LORE_EVENT_LOCK_FILE_ACQUIRE`, in a group whose `ignored` is `0` for an
/// acquired lock and `1` for one the branch already held, or `LORE_EVENT_LOCK_FILE_NOT_ACQUIRED`.
///
/// Through the original lock service, if some batches succeed and others fail, Lore can emit
/// `LORE_EVENT_LOCK_FILE_RELEASE_BEGIN` and `LORE_EVENT_LOCK_FILE_RELEASE` while attempting to
/// release locks, and `LORE_EVENT_LOCK_FILE_NOT_ACQUIRED`, with reason unknown, for each lock that
/// release didn't release.
#[unsafe(no_mangle)]
pub extern "C" fn lore_lock_file_acquire_async(
    globals: &LoreGlobalArgs,
    args: &LoreLockFileAcquireArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreLockFileStatusArgs = crate::lock::LoreLockFileStatusArgs;

/// Get the lock status of files in the repository.
///
/// Unless the call is forced, a path that the instance's view leaves out, or that an ignore rule
/// names and the instance's revision doesn't hold, is left out: the call doesn't read its lock,
/// which can be held, and reports it through `LORE_EVENT_FILTER_EXCLUDE`. Where the server doesn't
/// serve causal locks, the staged tree decides in place of the revision.
///
/// Where the server serves causal locks, each path is followed through its links to the repository
/// that owns its file, and the lock on the file is reported whichever branch of the file's scope
/// holds it. A path that names a directory fails the call with `LORE_ERROR_CODE_INVALID_PATH`, and
/// a path the instance's revision doesn't hold, or one behind a link that doesn't follow the
/// branch, is reported as ignored.
///
/// A call that fails because the server answers that its lock store is unavailable completes with
/// `LORE_ERROR_CODE_UNAVAILABLE`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Lock Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOCK_FILE_STATUS_BEGIN` | `lore_lock_file_status_begin_event_data_t` | Emitted before lock status results begin streaming |
/// | `LORE_EVENT_LOCK_FILE_STATUS` | `lore_lock_file_status_event_data_t` | Emitted for each locked file with owner and lock details |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted for each path left out; `reason` says which filter does |
#[unsafe(no_mangle)]
pub extern "C" fn lore_lock_file_status(
    globals: &LoreGlobalArgs,
    args: &LoreLockFileStatusArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_lock_file_status`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Lock Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOCK_FILE_STATUS_BEGIN` | `lore_lock_file_status_begin_event_data_t` | Emitted before lock status results begin streaming |
/// | `LORE_EVENT_LOCK_FILE_STATUS` | `lore_lock_file_status_event_data_t` | Emitted for each locked file with owner and lock details |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted for each path left out; `reason` says which filter does |
#[unsafe(no_mangle)]
pub extern "C" fn lore_lock_file_status_async(
    globals: &LoreGlobalArgs,
    args: &LoreLockFileStatusArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreLockFileQueryArgs = crate::lock::LoreLockFileQueryArgs;

/// Query which files are currently locked, optionally filtered by user or path.
///
/// This call does not take a cancel yet.
///
/// Unless the query is forced, a `path` that the instance's view leaves out, or that an ignore rule
/// names and the instance's revision doesn't hold, is left out: the call doesn't read its lock,
/// which can be held, reports it through `LORE_EVENT_FILTER_EXCLUDE`, and succeeds. Where the
/// server doesn't serve causal locks, the staged tree decides in place of the revision, and a query
/// that leaves its `path` out doesn't send `LORE_EVENT_LOCK_FILE_QUERY_BEGIN`.
///
/// A query giving both `owner` and `path` fails with `LORE_ERROR_CODE_INVALID_ARGUMENTS` before
/// the remote is asked. Where the server doesn't serve causal locks, a `path` without a `branch`
/// in `lore_lock_file_query_args_t` queries the current branch. Where it serves them, a query
/// without a `branch` lists the locks in the current branch's scope, a `path` without a `branch`
/// reports the lock on the path's file whichever branch of the file's scope holds it, a lock on a
/// file the current revision doesn't hold is named by its file ID, and a `path` that names a
/// directory fails the call with `LORE_ERROR_CODE_INVALID_PATH`.
///
/// A call that fails because the server answers that its lock store is unavailable completes with
/// `LORE_ERROR_CODE_UNAVAILABLE`.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Lock Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOCK_FILE_QUERY_BEGIN` | `lore_lock_file_query_begin_event_data_t` | Emitted before query results begin streaming |
/// | `LORE_EVENT_LOCK_FILE_QUERY` | `lore_lock_file_query_event_data_t` | Emitted for each file matching the query, with when its lock expires where the server serves causal locks |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted where `path` is left out; `reason` says which filter does |
#[unsafe(no_mangle)]
pub extern "C" fn lore_lock_file_query(
    globals: &LoreGlobalArgs,
    args: &LoreLockFileQueryArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_lock_file_query`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Lock Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOCK_FILE_QUERY_BEGIN` | `lore_lock_file_query_begin_event_data_t` | Emitted before query results begin streaming |
/// | `LORE_EVENT_LOCK_FILE_QUERY` | `lore_lock_file_query_event_data_t` | Emitted for each file matching the query, with when its lock expires where the server serves causal locks |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted where `path` is left out; `reason` says which filter does |
#[unsafe(no_mangle)]
pub extern "C" fn lore_lock_file_query_async(
    globals: &LoreGlobalArgs,
    args: &LoreLockFileQueryArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreLockFileReleaseArgs = crate::lock::LoreLockFileReleaseArgs;

/// Release file locks previously acquired by this client.
///
/// A file named in `paths` is treated the same whether or not the instance's view holds it. Unless
/// the release is forced, a path that an ignore rule names and the instance's revision doesn't hold
/// is left out and reported through `LORE_EVENT_FILTER_EXCLUDE`, and the other paths are processed
/// as if it weren't named. A call that leaves out every path succeeds and sends no release event.
/// Where the server doesn't serve causal locks, the staged tree decides in place of the revision: an
/// ignored file staged and not committed isn't left out, and the old path of an ignored file staged
/// or marked as moved is.
///
/// A file without a lock isn't reported, and doesn't keep the locks on the others held. Where the
/// server doesn't serve causal locks, the files go out in one or more requests, and a request that
/// names a file whose lock another user holds fails and releases nothing, unless the caller is a
/// repository `Owner` or `Admin`. The call then succeeds and reports the locks its other requests
/// released, or, where they released none, completes with that failure's code. A call that fails
/// once it sent a request may have released locks. Against such a server, a forced release without
/// paths sends no release event if the branch holds no lock, or none of the user `owner_id` or
/// `owner` names. An unforced release without paths sends none against any server.
///
/// Where the server serves causal locks, each path is followed through its links to the repository
/// that owns its file, and released there. A forced release with paths releases their locks whoever
/// holds them, one with `holder` and no paths every lock that user holds in the repository, and a
/// forced release with neither releases every lock the branch holds; without paths, only the
/// current repository's locks. A forced release releases the caller's own locks through `Release`,
/// which needs only that the caller holds them, and another user's, or every lock `holder` holds,
/// through `ForceRelease`, which needs a repository `Owner` or `Admin`. Against a server without
/// authentication, which records every caller as one user, a forced release without `holder`
/// releases every lock through `Release`, but those on paths for a user who can't be the caller,
/// through `ForceRelease`, which such a server refuses. A path that names a directory fails the
/// call with `LORE_ERROR_CODE_INVALID_PATH`, and any other the instance's revision doesn't hold, or
/// one behind a link that doesn't follow the branch, with `LORE_ERROR_CODE_FILE_NOT_FOUND`. A
/// release whose answer was lost with the connection can report that it found no lock although it
/// released the locks. Where the server doesn't serve causal locks, `holder` fails the call with
/// `LORE_ERROR_CODE_INVALID_ARGUMENTS`.
///
/// With `owner_id` or `owner`, the call releases only the locks held for that user, as the server
/// records the holder, and a file on which the user holds no lock counts as one without a lock.
/// `owner` names the user by name or by ID. With paths, the caller is known by their ID and by the
/// username the token of their login carries. Any other name or ID is looked up on the server where
/// it advertises a service for that: the call fails with `LORE_ERROR_CODE_INVALID_ARGUMENTS` before
/// it releases any lock where no single user has that name and no user that ID, and with the
/// lookup's code where that fails. Without such a service, the caller is also known by the display
/// name that token carries, and any other name is taken as an ID. In a call without paths, so is
/// one the service doesn't know.
///
/// Where the server serves causal locks, a release for a user that isn't forced releases only the
/// caller's own locks, so none for another user, which it logs as a warning. The caller is the
/// identity they send, or `<unknown>` where they send none, as one that supplies an identity token
/// alone sends none to a server without authentication. A server without authentication can record
/// a caller that sends an identity as `<unknown>` all the same. So there, for such a caller, the
/// call reads the locks on the paths first and releases only those held for that identity. The
/// locks held for `<unknown>` take a forced release for `<unknown>`. A release of paths for a user,
/// forced or not, leaves held a lock that passes to another user before its release. Where the
/// server doesn't serve causal locks, the call reads the locks on the paths first: a lock that
/// passes to another user around that read can still be released, and one taken just before it can
/// be missed. A dry run of a release of paths for a user that reads their locks reads them too, and
/// reports each the user holds or has reserved. One that would ask the server nothing, for another
/// user, reports that it found no lock. Any other dry run with paths reports each of them, whoever
/// holds its lock.
///
/// A call that fails because the server answers that its lock store is unavailable completes with
/// `LORE_ERROR_CODE_UNAVAILABLE`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Lock Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOCK_FILE_RELEASE_BEGIN` | `lore_lock_file_release_begin_event_data_t` | Starts a group of `count` release entries. If no unlock request fails and none returns a released path, `count` is `0` and `not_found` is `1` |
/// | `LORE_EVENT_LOCK_FILE_RELEASE` | `lore_lock_file_release_event_data_t` | Reports a released path, or a planned release in a dry run |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted for each path left out, as an ignore rule names it and the instance's revision doesn't hold it |
#[unsafe(no_mangle)]
pub extern "C" fn lore_lock_file_release(
    globals: &LoreGlobalArgs,
    args: &LoreLockFileReleaseArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_lock_file_release`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Lock Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOCK_FILE_RELEASE_BEGIN` | `lore_lock_file_release_begin_event_data_t` | Starts a group of `count` release entries. If no unlock request fails and none returns a released path, `count` is `0` and `not_found` is `1` |
/// | `LORE_EVENT_LOCK_FILE_RELEASE` | `lore_lock_file_release_event_data_t` | Reports a released path, or a planned release in a dry run |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted for each path left out, as an ignore rule names it and the instance's revision doesn't hold it |
#[unsafe(no_mangle)]
pub extern "C" fn lore_lock_file_release_async(
    globals: &LoreGlobalArgs,
    args: &LoreLockFileReleaseArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreLockFileRenewArgs = crate::lock::LoreLockFileRenewArgs;

/// Renew the leases of the locks a branch holds for the caller, so that each lasts a whole lease
/// from the renewal.
///
/// Each path is followed through its links to the repository that owns its file, and its lock
/// renewed there, whether or not the view holds the file. Unless the call is forced, a path that an
/// ignore rule names and the instance's revision doesn't hold is left out and reported through
/// `LORE_EVENT_FILTER_EXCLUDE`, and the other paths are processed as if it weren't named. A call
/// that leaves out every path succeeds and sends no lock event. With no paths, every lock the
/// branch holds for the caller in the current repository is renewed, as the server lists them; one
/// in a linked repository is renewed by its path, and a lock that went before the listing, such as
/// one that expired, isn't reported.
///
/// Each lock renewed is reported with its new expiry through `LORE_EVENT_LOCK_FILE_RENEW`, and each
/// file whose lock the branch doesn't hold for the caller, as it was released, expired, moved to
/// another branch or is held by another user, through `LORE_EVENT_LOCK_FILE_NOT_RENEWED`. Where
/// there is such a file, the call fails with `LORE_ERROR_CODE_LOCK_NOT_FOUND` once it has renewed
/// the others. On a server that trusts unsigned identities, where every lock on the branch is held
/// for callers that sent no identity, a call with no paths from a caller that sent one reports
/// those locks so.
///
/// Where the server can't be reached, the call fails with `LORE_ERROR_CODE_DISCONNECTED`, and an
/// offline call with `LORE_ERROR_CODE_NO_REMOTE`. Where it fails part way, the files of the
/// repositories it had finished are reported; renewing again is safe. Where the server doesn't
/// serve causal locks, the call renews nothing and fails with `LORE_ERROR_CODE_INVALID_ARGUMENTS`.
/// Before the call renews any lock, a path that names a directory fails it with
/// `LORE_ERROR_CODE_INVALID_PATH`, any other the instance's revision doesn't hold, an ignored one
/// too where the call is forced, or one behind a link that doesn't follow the branch, with
/// `LORE_ERROR_CODE_FILE_NOT_FOUND`, and paths through two links that show one repository at
/// different revisions or branches with `LORE_ERROR_CODE_LINK_PINS_DIVERGE`. With no paths, a
/// failure to read the files' paths fails the call once the locks are renewed, and the files are
/// reported by their IDs.
///
/// A call that fails because the server answers that its lock store is unavailable completes with
/// `LORE_ERROR_CODE_UNAVAILABLE`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Lock Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOCK_FILE_RENEW_BEGIN` | `lore_lock_file_renew_begin_event_data_t` | Comes before the `count` locks renewed or, in a dry run, the files whose locks the call would ask to renew. `count` is `0` where there was no lock to renew. Not sent where no lock was renewed and `LORE_EVENT_LOCK_FILE_NOT_RENEWED` is, where every path is left out, or where the call fails before it finishes a repository |
/// | `LORE_EVENT_LOCK_FILE_RENEW` | `lore_lock_file_renew_event_data_t` | Reports a file whose lock was renewed, with when it now expires, or, in a dry run, whose lock the call would ask to renew |
/// | `LORE_EVENT_LOCK_FILE_NOT_RENEWED` | `lore_lock_file_not_renewed_event_data_t` | Reports a file whose lock the branch doesn't hold for the caller, after the locks renewed |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted for each path left out, as an ignore rule names it and the instance's revision doesn't hold it |
#[unsafe(no_mangle)]
pub extern "C" fn lore_lock_file_renew(
    globals: &LoreGlobalArgs,
    args: &LoreLockFileRenewArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_lock_file_renew`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Lock Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOCK_FILE_RENEW_BEGIN` | `lore_lock_file_renew_begin_event_data_t` | Comes before the `count` locks renewed or, in a dry run, the files whose locks the call would ask to renew. `count` is `0` where there was no lock to renew. Not sent where no lock was renewed and `LORE_EVENT_LOCK_FILE_NOT_RENEWED` is, where every path is left out, or where the call fails before it finishes a repository |
/// | `LORE_EVENT_LOCK_FILE_RENEW` | `lore_lock_file_renew_event_data_t` | Reports a file whose lock was renewed, with when it now expires, or, in a dry run, whose lock the call would ask to renew |
/// | `LORE_EVENT_LOCK_FILE_NOT_RENEWED` | `lore_lock_file_not_renewed_event_data_t` | Reports a file whose lock the branch doesn't hold for the caller, after the locks renewed |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted for each path left out, as an ignore rule names it and the instance's revision doesn't hold it |
#[unsafe(no_mangle)]
pub extern "C" fn lore_lock_file_renew_async(
    globals: &LoreGlobalArgs,
    args: &LoreLockFileRenewArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreScopeCreateArgs = crate::scope::LoreScopeCreateArgs;

/// Create a scope in the repository, under the ID the arguments name or a new one. A create of an
/// archived scope's ID restores the scope under the name. The name `default`, a name a branch
/// can't take, an ID that isn't valid and the default scope's ID fail with
/// `LORE_ERROR_CODE_INVALID_ARGUMENTS` before the remote is asked.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Scope Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_SCOPE_CREATE` | `lore_scope_event_data_t` | Emitted with the created or restored scope |
#[unsafe(no_mangle)]
pub extern "C" fn lore_scope_create(
    globals: &LoreGlobalArgs,
    args: &LoreScopeCreateArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_scope_create`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Scope Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_SCOPE_CREATE` | `lore_scope_event_data_t` | Emitted with the created or restored scope |
#[unsafe(no_mangle)]
pub extern "C" fn lore_scope_create_async(
    globals: &LoreGlobalArgs,
    args: &LoreScopeCreateArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreScopeInfoArgs = crate::scope::LoreScopeInfoArgs;

/// Retrieve a scope of the repository by its ID, which names an archived scope too, or by the name
/// of a live scope.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Scope Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_SCOPE_INFO` | `lore_scope_event_data_t` | Emitted with the scope |
/// | `LORE_EVENT_SCOPE_LIVE_LATEST` | `lore_scope_live_latest_event_data_t` | Emitted after `SCOPE_INFO` with the scope's live latest count: how many latest entries, tombstones and pending marks the remote's lock store holds for it, where the remote has a causal lock store |
#[unsafe(no_mangle)]
pub extern "C" fn lore_scope_info(
    globals: &LoreGlobalArgs,
    args: &LoreScopeInfoArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_scope_info`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Scope Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_SCOPE_INFO` | `lore_scope_event_data_t` | Emitted with the scope |
/// | `LORE_EVENT_SCOPE_LIVE_LATEST` | `lore_scope_live_latest_event_data_t` | Emitted after `SCOPE_INFO` with the scope's live latest count: how many latest entries, tombstones and pending marks the remote's lock store holds for it, where the remote has a causal lock store |
#[unsafe(no_mangle)]
pub extern "C" fn lore_scope_info_async(
    globals: &LoreGlobalArgs,
    args: &LoreScopeInfoArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreScopeRenameArgs = crate::scope::LoreScopeRenameArgs;

/// Rename a live scope of the repository. The default scope's ID fails with
/// `LORE_ERROR_CODE_INVALID_ARGUMENTS` before the remote is asked.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Scope Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_SCOPE_RENAME` | `lore_scope_event_data_t` | Emitted with the renamed scope |
#[unsafe(no_mangle)]
pub extern "C" fn lore_scope_rename(
    globals: &LoreGlobalArgs,
    args: &LoreScopeRenameArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_scope_rename`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Scope Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_SCOPE_RENAME` | `lore_scope_event_data_t` | Emitted with the renamed scope |
#[unsafe(no_mangle)]
pub extern "C" fn lore_scope_rename_async(
    globals: &LoreGlobalArgs,
    args: &LoreScopeRenameArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreScopeArchiveArgs = crate::scope::LoreScopeArchiveArgs;

/// Archive a scope of the repository: its name stops naming it, and its ID, its record and the
/// branches in it stay. The default scope's ID fails with `LORE_ERROR_CODE_INVALID_ARGUMENTS`
/// before the remote is asked.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Scope Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_SCOPE_ARCHIVE` | `lore_scope_event_data_t` | Emitted with the archived scope |
#[unsafe(no_mangle)]
pub extern "C" fn lore_scope_archive(
    globals: &LoreGlobalArgs,
    args: &LoreScopeArchiveArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_scope_archive`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Scope Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_SCOPE_ARCHIVE` | `lore_scope_event_data_t` | Emitted with the archived scope |
#[unsafe(no_mangle)]
pub extern "C" fn lore_scope_archive_async(
    globals: &LoreGlobalArgs,
    args: &LoreScopeArchiveArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreScopePurgeArgs = crate::scope::LoreScopePurgeArgs;

/// Purge a scope of the repository, named by the ID `id` holds: the remote removes its record, its
/// name and the latest entries, tombstones and pending marks its lock store lists for it, and keeps
/// the locks held in it. A purge can't be undone. The remote refuses with
/// `LORE_ERROR_CODE_INVALID_ARGUMENTS` a scope that a live branch is in, and leaves it archived.
/// The remote runs a purge to its end even when the call stops waiting for it, as at the remote's
/// request timeout, which fails the call; `lore_scope_info` with the ID fails with
/// `LORE_ERROR_CODE_NOT_FOUND` once it's done. A scope the remote holds no record of, as a purge
/// that succeeded before leaves it, fails with `LORE_ERROR_CODE_NOT_FOUND`, and its ID can create a
/// fresh scope with `lore_scope_create`; on a `DynamoDB` lock store, whose scope listing can lag
/// its writes, an entry written shortly before the purge can outlive it. An `id` that isn't a scope
/// ID, and the default scope's ID, fail with `LORE_ERROR_CODE_INVALID_ARGUMENTS` before the remote
/// is asked. A dry run asks the remote nothing.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Scope Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_SCOPE_PURGE` | `lore_scope_event_data_t` | Emitted with the purged scope's ID, archived, with an empty name, creator and creation time |
#[unsafe(no_mangle)]
pub extern "C" fn lore_scope_purge(
    globals: &LoreGlobalArgs,
    args: &LoreScopePurgeArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_scope_purge`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Scope Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_SCOPE_PURGE` | `lore_scope_event_data_t` | Emitted with the purged scope's ID, archived, with an empty name, creator and creation time |
#[unsafe(no_mangle)]
pub extern "C" fn lore_scope_purge_async(
    globals: &LoreGlobalArgs,
    args: &LoreScopePurgeArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreLinkAddArgs = crate::link::LoreLinkAddArgs;

/// Add a link to another repository.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Link Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REPOSITORY_CLONE_BEGIN` | `lore_repository_clone_begin_event_data_t` | Emitted when cloning a linked repository begins |
/// | `LORE_EVENT_REPOSITORY_CLONE_END` | `lore_repository_clone_end_event_data_t` | Emitted when cloning a linked repository completes |
/// | `LORE_EVENT_LINK_BRANCH_CREATE` | `lore_link_branch_create_event_data_t` | Emitted when branching is enabled, reporting whether the link's branch was created or an existing one reused |
/// | `LORE_EVENT_LINK_CHANGE` | `lore_link_change_event_data_t` | Emitted when the link has been added and saved |
#[unsafe(no_mangle)]
pub extern "C" fn lore_link_add(
    globals: &LoreGlobalArgs,
    args: &LoreLinkAddArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_link_add`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Link Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REPOSITORY_CLONE_BEGIN` | `lore_repository_clone_begin_event_data_t` | Emitted when cloning a linked repository begins |
/// | `LORE_EVENT_REPOSITORY_CLONE_END` | `lore_repository_clone_end_event_data_t` | Emitted when cloning a linked repository completes |
/// | `LORE_EVENT_LINK_BRANCH_CREATE` | `lore_link_branch_create_event_data_t` | Emitted when branching is enabled, reporting whether the link's branch was created or an existing one reused |
/// | `LORE_EVENT_LINK_CHANGE` | `lore_link_change_event_data_t` | Emitted when the link has been added and saved |
#[unsafe(no_mangle)]
pub extern "C" fn lore_link_add_async(
    globals: &LoreGlobalArgs,
    args: &LoreLinkAddArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreLinkRemoveArgs = crate::link::LoreLinkRemoveArgs;

/// Remove a link to another repository.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Link Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LINK_CHANGE` | `lore_link_change_event_data_t` | Emitted when the link has been removed |
#[unsafe(no_mangle)]
pub extern "C" fn lore_link_remove(
    globals: &LoreGlobalArgs,
    args: &LoreLinkRemoveArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_link_remove`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Link Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LINK_CHANGE` | `lore_link_change_event_data_t` | Emitted when the link has been removed |
#[unsafe(no_mangle)]
pub extern "C" fn lore_link_remove_async(
    globals: &LoreGlobalArgs,
    args: &LoreLinkRemoveArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreLinkInfoArgs = crate::link::LoreLinkInfoArgs;

/// Report detailed information about a single repository link.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Link Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LINK_INFO` | `lore_link_info_event_data_t` | Emitted once for the described link |
#[unsafe(no_mangle)]
pub extern "C" fn lore_link_info(
    globals: &LoreGlobalArgs,
    args: &LoreLinkInfoArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_link_info`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Link Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LINK_INFO` | `lore_link_info_event_data_t` | Emitted once for the described link |
#[unsafe(no_mangle)]
pub extern "C" fn lore_link_info_async(
    globals: &LoreGlobalArgs,
    args: &LoreLinkInfoArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreLinkListArgs = crate::link::LoreLinkListArgs;

/// List all repository links configured in the current repository.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Link Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LINK_ENTRY` | `lore_link_entry_event_data_t` | Emitted for each linked repository |
#[unsafe(no_mangle)]
pub extern "C" fn lore_link_list(
    globals: &LoreGlobalArgs,
    args: &LoreLinkListArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_link_list`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Link Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LINK_ENTRY` | `lore_link_entry_event_data_t` | Emitted for each linked repository |
#[unsafe(no_mangle)]
pub extern "C" fn lore_link_list_async(
    globals: &LoreGlobalArgs,
    args: &LoreLinkListArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreLinkListStagedArgs = crate::link::LoreLinkListStagedArgs;

/// List the links whose linked repositories hold staged changes, including nested links.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Link Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LINK_STAGED_ENTRY` | `lore_link_staged_entry_event_data_t` | Emitted for each link with staged changes |
#[unsafe(no_mangle)]
pub extern "C" fn lore_link_list_staged(
    globals: &LoreGlobalArgs,
    args: &LoreLinkListStagedArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_link_list_staged`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Link Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LINK_STAGED_ENTRY` | `lore_link_staged_entry_event_data_t` | Emitted for each link with staged changes |
#[unsafe(no_mangle)]
pub extern "C" fn lore_link_list_staged_async(
    globals: &LoreGlobalArgs,
    args: &LoreLinkListStagedArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreLinkUpdateArgs = crate::link::LoreLinkUpdateArgs;

/// Update properties of an existing repository link.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Link Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LINK_CHANGE` | `lore_link_change_event_data_t` | Emitted when a link property is updated or finalized |
#[unsafe(no_mangle)]
pub extern "C" fn lore_link_update(
    globals: &LoreGlobalArgs,
    args: &LoreLinkUpdateArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_link_update`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Link Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LINK_CHANGE` | `lore_link_change_event_data_t` | Emitted when a link property is updated or finalized |
#[unsafe(no_mangle)]
pub extern "C" fn lore_link_update_async(
    globals: &LoreGlobalArgs,
    args: &LoreLinkUpdateArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRepositoryCloneArgs = crate::repository::LoreRepositoryCloneArgs;

/// Clone a remote repository to a local path.
///
/// A cancel stops the call where it makes an ordinary instance, as `lore_cancel` describes, and the
/// call completes with `LORE_ERROR_CODE_CANCELLED`; where it makes a virtual instance, the call
/// does not take a cancel yet. The call stops before it removes the Lore directory `force`
/// replaces, before each step that reads from the remote ahead of creating the instance, while it
/// waits for the connection to the remote to be established or for the remote's repository service,
/// while it waits for another call on the same path or, as it opens the instance, for another call
/// or process to let go of one of its stores, before it resolves the revision to clone and loads
/// that revision's state, before it opens its session with the remote, while a request to the
/// remote waits to be sent again after the remote asked it to slow down or while its connection
/// reconnects, before each root file it reads, each directory it walks, each linked tree it enters
/// and each file it starts to write, between the fragments of a file stored as several fragments,
/// and once its files are written. A connect the call waited for runs to its end without it, and a
/// later call takes the connection it established.
///
/// Stopped before it creates the instance, the call leaves nothing at the path, apart from
/// removing the Lore directory `force` replaces. Stopped before its files, it leaves a registered
/// instance on the repository's default branch with no current revision, and its working tree as
/// it was. Stopped during its files, it leaves an instance whose anchor names the cloned branch and
/// revision, with its stores flushed, and whose working tree holds the directories made so far
/// and, of the revision's files, those written whole, those already at their path that matched the
/// revision or that `force` had not yet replaced, and no others, apart from each file stored as
/// several fragments whose write the cancel stopped, which is left at full size with zeros where
/// its content was not yet written. A modified time is recorded only for a file written whole or
/// kept, so a status with scan reports the others as modified or deleted. The cloned branch's
/// local latest is recorded, unless the local store could not read the branch's metadata and the
/// cancel stopped the read of the branch on the remote, which leaves the branch with no local
/// latest; a sync or a commit in the instance works from either. Nothing is written to the remote.
/// Over a shared store the instance stays registered, and the removal of the store's lost
/// registrations stops before its next removal, reporting each it made.
///
/// Creating the instance, and the records that end the call, its modified-time records, anchor,
/// branch records and flush, the end of its file operation and the end of the removal of lost
/// registrations, take no cancel: a cancel that arrives in them leaves the call to finish them and
/// report its own status. The time from the cancel to `LORE_EVENT_COMPLETE` is bounded by the file
/// writes in flight, up to 10000, each run to its end except the write of a file stored as several
/// fragments, which stops at its next fragment, by the records at the end, whose length grows with
/// the files written, by the removal of lost registrations, which grows with the registrations in
/// the store where the cancel arrives in those records, by a request to the remote already sent,
/// which runs to its answer, and by creating the instance where the cancel arrives during it.
/// Events sent before the cancel are still delivered.
///
/// A clone needs the remote, so the `offline` global argument does not keep it from connecting: it
/// prepares the clone for working offline instead. With `offline` or `cache`, a clone that writes
/// its files caches every file metadata block of the cloned revision, which staging and committing
/// write to, so both work without the remote, and fails if it cannot. A bare or virtual clone writes
/// no files and reads them from the remote when a call needs them.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Repository Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REPOSITORY_CLONE_BEGIN` | `lore_repository_clone_begin_event_data_t` | Emitted when clone begins, includes remote URL and target path |
/// | `LORE_EVENT_REPOSITORY_CLONE_PROGRESS` | `lore_repository_clone_progress_event_data_t` | Emitted periodically during clone with progress data |
/// | `LORE_EVENT_REPOSITORY_CLONE_END` | `lore_repository_clone_end_event_data_t` | Emitted only when the clone succeeds; `LORE_EVENT_COMPLETE` reports the outcome of every clone |
/// | `LORE_EVENT_REPOSITORY_INSTANCE` | `lore_repository_instance_event_data_t` | Over a shared store, one for each instance registration the clone removes because its data is missing from the local store or malformed, with `stale` 4. A clone reports no `stale` 1 to 3: it leaves a stale instance registered |
/// | `LORE_EVENT_REVISION_SYNC_TARGET` | `lore_revision_sync_target_event_data_t` | Emitted after resolving the target revision to sync during clone |
/// | `LORE_EVENT_REVISION_SYNC_FILE` | `lore_revision_sync_file_event_data_t` | Emitted for each file written during initial sync |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted periodically during initial file sync |
/// | `LORE_EVENT_REVISION_SYNC_REVISION` | `lore_revision_sync_revision_event_data_t` | Emitted with the resulting revision |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted for each path excluded by view filters |
/// | `LORE_EVENT_FRAGMENT_WRITE` | `lore_fragment_write_event_data_t` | Emitted for each fragment written to the local store |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_clone(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryCloneArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_clone`.
///
/// A cancel stops the call where it makes an ordinary instance, as `lore_cancel` describes, and the
/// call completes with `LORE_ERROR_CODE_CANCELLED`; where it makes a virtual instance, the call
/// does not take a cancel yet. The call stops before it removes the Lore directory `force`
/// replaces, before each step that reads from the remote ahead of creating the instance, while it
/// waits for the connection to the remote to be established or for the remote's repository service,
/// while it waits for another call on the same path or, as it opens the instance, for another call
/// or process to let go of one of its stores, before it resolves the revision to clone and loads
/// that revision's state, before it opens its session with the remote, while a request to the
/// remote waits to be sent again after the remote asked it to slow down or while its connection
/// reconnects, before each root file it reads, each directory it walks, each linked tree it enters
/// and each file it starts to write, between the fragments of a file stored as several fragments,
/// and once its files are written. A connect the call waited for runs to its end without it, and a
/// later call takes the connection it established.
///
/// Stopped before it creates the instance, the call leaves nothing at the path, apart from
/// removing the Lore directory `force` replaces. Stopped before its files, it leaves a registered
/// instance on the repository's default branch with no current revision, and its working tree as
/// it was. Stopped during its files, it leaves an instance whose anchor names the cloned branch and
/// revision, with its stores flushed, and whose working tree holds the directories made so far
/// and, of the revision's files, those written whole, those already at their path that matched the
/// revision or that `force` had not yet replaced, and no others, apart from each file stored as
/// several fragments whose write the cancel stopped, which is left at full size with zeros where
/// its content was not yet written. A modified time is recorded only for a file written whole or
/// kept, so a status with scan reports the others as modified or deleted. The cloned branch's
/// local latest is recorded, unless the local store could not read the branch's metadata and the
/// cancel stopped the read of the branch on the remote, which leaves the branch with no local
/// latest; a sync or a commit in the instance works from either. Nothing is written to the remote.
/// Over a shared store the instance stays registered, and the removal of the store's lost
/// registrations stops before its next removal, reporting each it made.
///
/// Creating the instance, and the records that end the call, its modified-time records, anchor,
/// branch records and flush, the end of its file operation and the end of the removal of lost
/// registrations, take no cancel: a cancel that arrives in them leaves the call to finish them and
/// report its own status. The time from the cancel to `LORE_EVENT_COMPLETE` is bounded by the file
/// writes in flight, up to 10000, each run to its end except the write of a file stored as several
/// fragments, which stops at its next fragment, by the records at the end, whose length grows with
/// the files written, by the removal of lost registrations, which grows with the registrations in
/// the store where the cancel arrives in those records, by a request to the remote already sent,
/// which runs to its answer, and by creating the instance where the cancel arrives during it.
/// Events sent before the cancel are still delivered.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Repository Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REPOSITORY_CLONE_BEGIN` | `lore_repository_clone_begin_event_data_t` | Emitted when clone begins, includes remote URL and target path |
/// | `LORE_EVENT_REPOSITORY_CLONE_PROGRESS` | `lore_repository_clone_progress_event_data_t` | Emitted periodically during clone with progress data |
/// | `LORE_EVENT_REPOSITORY_CLONE_END` | `lore_repository_clone_end_event_data_t` | Emitted only when the clone succeeds; `LORE_EVENT_COMPLETE` reports the outcome of every clone |
/// | `LORE_EVENT_REPOSITORY_INSTANCE` | `lore_repository_instance_event_data_t` | Over a shared store, one for each instance registration the clone removes because its data is missing from the local store or malformed, with `stale` 4. A clone reports no `stale` 1 to 3: it leaves a stale instance registered |
/// | `LORE_EVENT_REVISION_SYNC_TARGET` | `lore_revision_sync_target_event_data_t` | Emitted after resolving the target revision to sync during clone |
/// | `LORE_EVENT_REVISION_SYNC_FILE` | `lore_revision_sync_file_event_data_t` | Emitted for each file written during initial sync |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted periodically during initial file sync |
/// | `LORE_EVENT_REVISION_SYNC_REVISION` | `lore_revision_sync_revision_event_data_t` | Emitted with the resulting revision |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted for each path excluded by view filters |
/// | `LORE_EVENT_FRAGMENT_WRITE` | `lore_fragment_write_event_data_t` | Emitted for each fragment written to the local store |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_clone_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryCloneArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRepositoryInfoArgs = crate::repository::LoreRepositoryInfoArgs;

/// Retrieve metadata about the current repository.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Repository Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REPOSITORY_DATA` | `lore_repository_data_event_data_t` | Emitted with repository metadata (name, URL, branch info, etc.) |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_info(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryInfoArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_info`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Repository Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REPOSITORY_DATA` | `lore_repository_data_event_data_t` | Emitted with repository metadata (name, URL, branch info, etc.) |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_info_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryInfoArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRepositoryDumpArgs = crate::repository::LoreRepositoryDumpArgs;

/// Dump the internal state of the repository for diagnostic purposes.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Repository Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REPOSITORY_DUMP_BEGIN` | `lore_repository_dump_begin_event_data_t` | Emitted before dump output begins |
/// | `LORE_EVENT_REPOSITORY_DUMP_END` | `lore_repository_dump_end_event_data_t` | Emitted when dump completes |
/// | `LORE_EVENT_REPOSITORY_STATE_DUMP` | `lore_repository_state_dump_event_data_t` | Emitted with repository state summary |
/// | `LORE_EVENT_REPOSITORY_STATE_DUMP_NODE` | `lore_repository_state_dump_node_event_data_t` | Emitted for each node in the state tree |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_dump(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryDumpArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_dump`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Repository Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REPOSITORY_DUMP_BEGIN` | `lore_repository_dump_begin_event_data_t` | Emitted before dump output begins |
/// | `LORE_EVENT_REPOSITORY_DUMP_END` | `lore_repository_dump_end_event_data_t` | Emitted when dump completes |
/// | `LORE_EVENT_REPOSITORY_STATE_DUMP` | `lore_repository_state_dump_event_data_t` | Emitted with repository state summary |
/// | `LORE_EVENT_REPOSITORY_STATE_DUMP_NODE` | `lore_repository_state_dump_node_event_data_t` | Emitted for each node in the state tree |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_dump_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryDumpArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRepositoryCreateArgs = crate::repository::LoreRepositoryCreateArgs;
pub type LoreRepositoryCreateMetadata = crate::repository::LoreRepositoryCreateMetadata;

/// Create a new Lore repository on the remote server.
///
/// A cancel stops a create that makes an ordinary instance, as `lore_cancel` describes, and the
/// call completes with `LORE_ERROR_CODE_CANCELLED`; a create that makes a virtual instance does not
/// take a cancel yet. The create stops only before it removes the Lore directory `force` replaces,
/// while it waits for the connection to the remote to be established or for the remote's repository
/// service, and before its request to create the repository on the remote, or before its first
/// write where it creates the repository offline. Stopped there, it leaves nothing at the path,
/// apart from removing the Lore directory `force` replaces, and asks the remote for nothing. A
/// connect it waited for runs to its end without it, and a later call takes the connection it
/// established. From just before its request it takes no cancel and runs to its end: the remote's
/// answer, up to the reconnects and the retries of a throttled request the client makes, then any
/// wait for another call on the same path or another process to let go of a store it opens, a fixed
/// number of writes of the instance's records, the shared store it uses, created where it is used
/// for the first time, and one flush; a cancel that arrives then leaves the call to report its own
/// status, and that stretch bounds the time from the cancel to `LORE_EVENT_COMPLETE`. Events sent
/// before the cancel are still delivered.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Repository Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REPOSITORY_CREATE` | `lore_repository_create_event_data_t` | Emitted when the repository has been successfully created |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_create(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryCreateArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_create`.
///
/// A cancel stops a create that makes an ordinary instance, as `lore_cancel` describes, and the
/// call completes with `LORE_ERROR_CODE_CANCELLED`; a create that makes a virtual instance does not
/// take a cancel yet. The create stops only before it removes the Lore directory `force` replaces,
/// while it waits for the connection to the remote to be established or for the remote's repository
/// service, and before its request to create the repository on the remote, or before its first
/// write where it creates the repository offline. Stopped there, it leaves nothing at the path,
/// apart from removing the Lore directory `force` replaces, and asks the remote for nothing. A
/// connect it waited for runs to its end without it, and a later call takes the connection it
/// established. From just before its request it takes no cancel and runs to its end: the remote's
/// answer, up to the reconnects and the retries of a throttled request the client makes, then any
/// wait for another call on the same path or another process to let go of a store it opens, a fixed
/// number of writes of the instance's records, the shared store it uses, created where it is used
/// for the first time, and one flush; a cancel that arrives then leaves the call to report its own
/// status, and that stretch bounds the time from the cancel to `LORE_EVENT_COMPLETE`. Events sent
/// before the cancel are still delivered.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Repository Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REPOSITORY_CREATE` | `lore_repository_create_event_data_t` | Emitted when the repository has been successfully created |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_create_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryCreateArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRepositoryDeleteArgs = crate::repository::LoreRepositoryDeleteArgs;

/// Delete a Lore repository on the remote server.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops before it connects to the remote, while it waits for
/// the connection to the remote and for the remote's repository service, and before it asks the
/// remote to delete the repository, which then stays as it was. From there it runs to its end and
/// reports its own status. A connect a cancelled call waited for runs to its end, and a later call
/// takes the connection it established.
///
/// With `offline` set in `lore_global_args_t`, `status` is error code 111 (no remote), and the call
/// does not contact the remote.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_delete(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryDeleteArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_delete`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops before it connects to the remote, while it waits for
/// the connection to the remote and for the remote's repository service, and before it asks the
/// remote to delete the repository, which then stays as it was. From there it runs to its end and
/// reports its own status. A connect a cancelled call waited for runs to its end, and a later call
/// takes the connection it established.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_delete_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryDeleteArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRepositoryRenameArgs = crate::repository::LoreRepositoryRenameArgs;

/// Rename a Lore repository on the remote server to `name` in `lore_repository_rename_args_t`.
/// The repository keeps its ID.
///
/// This call does not take a cancel yet.
///
/// `repository_url` is a URL, or a repository name or ID on the remote of the repository at
/// `repository_path` in `lore_global_args_t`. An ID is sent as is. When `repository_url` is
/// empty, the call renames the repository of the instance at `repository_path`.
///
/// With `offline` set in `lore_global_args_t`, `status` is error code 111 (no remote) for a valid
/// `name`, and the call does not contact the remote.
///
/// On failure, `status` is error code 9 (not supported) when the remote cannot rename
/// repositories, and error code 54 (rename incomplete) when the remote can have stopped the
/// rename after its checks passed. Error codes 28 (disconnected) and 31 (slow down) can also
/// follow a rename the remote started. The same rename, made again, completes it, and a rename
/// back to the old name abandons it. A repeat that fails because another repository holds the
/// new name is abandoned in the same way, by a rename back to the old name. Make the repeat by URL and ID, `<remote_url>/<id>`, which
/// the message of error code 54 names: a repeat by the old name can fail, since the remote can
/// already have released that name. A caller that must repeat without reading the message
/// addresses the repository by URL and ID from the start, as `lore_repository_info` reports
/// them.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_rename(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryRenameArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_rename`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_rename_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryRenameArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRepositoryPrefetchArgs = crate::repository::LoreRepositoryPrefetchArgs;

/// Fetch a revision's tree and file content into a local store, and return when the fetch ends.
///
/// With an empty `repository_url` in `lore_repository_prefetch_args_t`, the call fetches into
/// the store of the instance at `repository_path` in `lore_global_args_t`, and keeps to that
/// instance's view filter. With a `repository_url`, it fetches into the shared store for that
/// URL and creates the store where it does not exist.
///
/// The call fetches the paths and node blocks the access recording `prefetch` names, or the
/// content of every file with `all`, across the links of the revision. A path the revision does
/// not hold is skipped and is not a failure.
///
/// An item that fails to fetch does not stop the call. The first items that fail with a cause
/// of their own are each reported with `LORE_EVENT_REPOSITORY_PREFETCH_ITEM_FAILED`. Once
/// more of those have failed than are reported one by one,
/// `LORE_EVENT_REPOSITORY_PREFETCH_MANY_FAILED` says so once. An item that fails for a cause
/// already reported, as a path below a link that failed to load, has no event of its own.
/// `LORE_EVENT_REPOSITORY_PREFETCH_END` counts every failed item. A call with a failed item
/// fails with the error code of its highest-severity failure. With `no_block` in
/// `lore_global_args_t`, a call with a `repository_url` fails with
/// `LORE_ERROR_CODE_WOULD_BLOCK` where another process holds the shared store. A call that
/// resolves its paths through an SWFS instance fails with `LORE_ERROR_CODE_CANCELLED` where
/// that instance unmounts.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Function-Specific Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REPOSITORY_PREFETCH_BEGIN` | `lore_repository_prefetch_begin_event_data_t` | Emitted once the revision is resolved, before anything is fetched |
/// | `LORE_EVENT_REPOSITORY_PREFETCH_PROGRESS` | `lore_repository_prefetch_progress_event_data_t` | Emitted periodically while the prefetch runs |
/// | `LORE_EVENT_REPOSITORY_PREFETCH_ITEM_FAILED` | `lore_repository_prefetch_item_failed_event_data_t` | Emitted for each of the first items that fail to fetch |
/// | `LORE_EVENT_REPOSITORY_PREFETCH_MANY_FAILED` | `lore_repository_prefetch_many_failed_event_data_t` | Emitted once, when more items have failed than are reported one by one |
/// | `LORE_EVENT_REPOSITORY_PREFETCH_END` | `lore_repository_prefetch_end_event_data_t` | Emitted after every begin event, when the prefetch ends, fails or is cancelled, with its counts and whether every item was fetched |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_prefetch(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryPrefetchArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_prefetch`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Function-Specific Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REPOSITORY_PREFETCH_BEGIN` | `lore_repository_prefetch_begin_event_data_t` | Emitted once the revision is resolved, before anything is fetched |
/// | `LORE_EVENT_REPOSITORY_PREFETCH_PROGRESS` | `lore_repository_prefetch_progress_event_data_t` | Emitted periodically while the prefetch runs |
/// | `LORE_EVENT_REPOSITORY_PREFETCH_ITEM_FAILED` | `lore_repository_prefetch_item_failed_event_data_t` | Emitted for each of the first items that fail to fetch |
/// | `LORE_EVENT_REPOSITORY_PREFETCH_MANY_FAILED` | `lore_repository_prefetch_many_failed_event_data_t` | Emitted once, when more items have failed than are reported one by one |
/// | `LORE_EVENT_REPOSITORY_PREFETCH_END` | `lore_repository_prefetch_end_event_data_t` | Emitted after every begin event, when the prefetch ends, fails or is cancelled, with its counts and whether every item was fetched |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_prefetch_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryPrefetchArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRepositoryFlushArgs = crate::repository::LoreRepositoryFlushArgs;

/// Flush pending repository state to persistent storage.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for the library's outstanding tasks.
/// Those tasks run to their end without it, and a later `lore_repository_flush` and
/// `lore_shutdown` wait for them. A cancel changes nothing a later call can observe.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_flush(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryFlushArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_flush`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for the library's outstanding tasks.
/// Those tasks run to their end without it, and a later `lore_repository_flush` and
/// `lore_shutdown` wait for them. A cancel changes nothing a later call can observe.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_flush_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryFlushArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRepositoryGcArgs = crate::repository::LoreRepositoryGcArgs;

/// Run garbage collection to reclaim unreferenced storage in the repository.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, for the connection to the remote to be established as it opens the instance, and for a
/// collection in flight, the library's own or another call's, to end its eviction or its step of
/// compaction. It also stops before eviction, before each group of the store it evicts, before each
/// step of compaction, and in each group it compacts before it sizes each bucket and before it
/// evicts each bucket, after the group's eviction, and before each packfile it rewrites. The
/// eviction done so far is written, or left to the library's delayed writes, and a packfile being
/// rewritten is rewritten to its end first. These, an upgrade the open makes of a local store an
/// earlier release created, the load of the store's index before eviction, and the measuring of
/// the store at the start of compaction bound the time from the cancel to `LORE_EVENT_COMPLETE`.
/// A later `lore_repository_gc` resumes compaction at the step the call stopped in. Each
/// `LORE_EVENT_EVICTION_BEGIN` and `LORE_EVENT_COMPACTION_BEGIN` the call sent is followed by its
/// `LORE_EVENT_EVICTION_END` or `LORE_EVENT_COMPACTION_END`. A call whose collection ends as the
/// cancel arrives, or whose step of compaction fails as the cancel stops it, completes with the
/// status it has without the cancel. Collection the library runs by itself, periodically or after a
/// call loads the store, is not stopped. The stores stay consistent and usable, as a process that
/// dies at that point leaves them.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_gc(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryGcArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_gc`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, for the connection to the remote to be established as it opens the instance, and for a
/// collection in flight, the library's own or another call's, to end its eviction or its step of
/// compaction. It also stops before eviction, before each group of the store it evicts, before each
/// step of compaction, and in each group it compacts before it sizes each bucket and before it
/// evicts each bucket, after the group's eviction, and before each packfile it rewrites. The
/// eviction done so far is written, or left to the library's delayed writes, and a packfile being
/// rewritten is rewritten to its end first. These, an upgrade the open makes of a local store an
/// earlier release created, the load of the store's index before eviction, and the measuring of
/// the store at the start of compaction bound the time from the cancel to `LORE_EVENT_COMPLETE`.
/// A later `lore_repository_gc` resumes compaction at the step the call stopped in. Each
/// `LORE_EVENT_EVICTION_BEGIN` and `LORE_EVENT_COMPACTION_BEGIN` the call sent is followed by its
/// `LORE_EVENT_EVICTION_END` or `LORE_EVENT_COMPACTION_END`. A call whose collection ends as the
/// cancel arrives, or whose step of compaction fails as the cancel stops it, completes with the
/// status it has without the cancel. Collection the library runs by itself, periodically or after a
/// call loads the store, is not stopped. The stores stay consistent and usable, as a process that
/// dies at that point leaves them.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_gc_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryGcArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRepositoryReleaseArgs = crate::repository::LoreRepositoryReleaseArgs;

/// Release all cached store references for the given repository path.
///
/// This call does not take a cancel.
///
/// Frees cached in-memory store data. Disk-backed stores are not forced closed:
/// each is released once nothing uses it, and a later open reuses one that is still
/// alive, which the store epoch keeps current with what other processes wrote.
/// Any active repository contexts for this path remain valid.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_release(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryReleaseArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_release`.
///
/// This call does not take a cancel.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_release_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryReleaseArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreLayerAddArgs = crate::layer::LoreLayerAddArgs;

/// Add a new layer to the repository configuration.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Layer Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LAYER_ADD` | `lore_layer_add_event_data_t` | Emitted when a layer has been successfully added |
#[unsafe(no_mangle)]
pub extern "C" fn lore_layer_add(
    globals: &LoreGlobalArgs,
    args: &LoreLayerAddArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_layer_add`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Layer Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LAYER_ADD` | `lore_layer_add_event_data_t` | Emitted when a layer has been successfully added |
#[unsafe(no_mangle)]
pub extern "C" fn lore_layer_add_async(
    globals: &LoreGlobalArgs,
    args: &LoreLayerAddArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreLayerRemoveArgs = crate::layer::LoreLayerRemoveArgs;

/// Remove a layer from the repository configuration.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_layer_remove(
    globals: &LoreGlobalArgs,
    args: &LoreLayerRemoveArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_layer_remove`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_layer_remove_async(
    globals: &LoreGlobalArgs,
    args: &LoreLayerRemoveArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreLayerListArgs = crate::layer::LoreLayerListArgs;

/// List all layers configured in the repository.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Layer Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LAYER_ENTRY` | `lore_layer_entry_event_data_t` | Emitted for each layer configured in the repository |
#[unsafe(no_mangle)]
pub extern "C" fn lore_layer_list(
    globals: &LoreGlobalArgs,
    args: &LoreLayerListArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_layer_list`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Layer Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LAYER_ENTRY` | `lore_layer_entry_event_data_t` | Emitted for each layer configured in the repository |
#[unsafe(no_mangle)]
pub extern "C" fn lore_layer_list_async(
    globals: &LoreGlobalArgs,
    args: &LoreLayerListArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRepositoryListArgs = crate::repository::LoreRepositoryListArgs;

/// List all repositories available on the remote server.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Repository Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REPOSITORY_LIST_ENTRY` | `lore_repository_list_entry_event_data_t` | Emitted for each repository found |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_list(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryListArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_list`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Repository Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REPOSITORY_LIST_ENTRY` | `lore_repository_list_entry_event_data_t` | Emitted for each repository found |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_list_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryListArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRepositoryStatusArgs = crate::repository::LoreRepositoryStatusArgs;

/// Show the working directory status, including staged, dirty, and conflicted files.
///
/// A cancel stops a call with `scan`, `check_dirty` or `reset` set, as `lore_cancel` describes, and
/// the call completes with `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another
/// call of the process that changes the instance, for another call or process to let go of the
/// instance or of one of its stores, and for the connection to the remote to be established as it
/// opens the instance. It also stops before `reset` drops the staged changes of the instance, while
/// its query of the branch's remote latest waits to be sent again after the remote asked it to slow
/// down or while the connection reconnects, before each path it scans and each directory of the
/// working tree a scan reads, before each directory it counts and each step of the comparison of
/// the staged changes, once its scans end, and with `revision_only` once it has reported the
/// revision. Stopped there, it stores nothing: the staged changes and dirty marks of the instance,
/// of its layers and of its links stay as they were. Once `reset` has dropped the staged changes of
/// the instance, a stop leaves nothing staged and no file marked dirty in the instance, while its
/// layers keep theirs, and files changed on disk stay unmarked until a status with `scan` finds
/// them again. It can leave modified-time records for files it found holding the current revision's
/// content. The directories its scans have in flight, the reads of the stores and the requests to
/// the remote up to that point finish first, which bounds the time from the cancel to
/// `LORE_EVENT_COMPLETE`. Once its scans end it takes no cancel: it settles the links whose dirty
/// marks `check_dirty` cleared and stores the staged changes of the instance and of each layer,
/// which the links settled, the staged changes it changed and the layers bound. Events sent before
/// the cancel are still delivered.
///
/// The call does not take a cancel yet without `scan`, `check_dirty` and `reset`, or on a virtual
/// instance.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Repository Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REPOSITORY_STATUS_REVISION` | `lore_repository_status_revision_event_data_t` | Emitted with current and staged revision info |
/// | `LORE_EVENT_REPOSITORY_STATUS_FILE` | `lore_repository_status_file_event_data_t` | Emitted for each file with pending changes, conflict status, or untracked status |
/// | `LORE_EVENT_PATH_IGNORE` | `lore_path_ignore_event_data_t` | Emitted for each path excluded by ignore rules |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_status(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryStatusArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_status`.
///
/// A cancel stops a call with `scan`, `check_dirty` or `reset` set, as `lore_cancel` describes, and
/// the call completes with `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another
/// call of the process that changes the instance, for another call or process to let go of the
/// instance or of one of its stores, and for the connection to the remote to be established as it
/// opens the instance. It also stops before `reset` drops the staged changes of the instance, while
/// its query of the branch's remote latest waits to be sent again after the remote asked it to slow
/// down or while the connection reconnects, before each path it scans and each directory of the
/// working tree a scan reads, before each directory it counts and each step of the comparison of
/// the staged changes, once its scans end, and with `revision_only` once it has reported the
/// revision. Stopped there, it stores nothing: the staged changes and dirty marks of the instance,
/// of its layers and of its links stay as they were. Once `reset` has dropped the staged changes of
/// the instance, a stop leaves nothing staged and no file marked dirty in the instance, while its
/// layers keep theirs, and files changed on disk stay unmarked until a status with `scan` finds
/// them again. It can leave modified-time records for files it found holding the current revision's
/// content. The directories its scans have in flight, the reads of the stores and the requests to
/// the remote up to that point finish first, which bounds the time from the cancel to
/// `LORE_EVENT_COMPLETE`. Once its scans end it takes no cancel: it settles the links whose dirty
/// marks `check_dirty` cleared and stores the staged changes of the instance and of each layer,
/// which the links settled, the staged changes it changed and the layers bound. Events sent before
/// the cancel are still delivered.
///
/// The call does not take a cancel yet without `scan`, `check_dirty` and `reset`, or on a virtual
/// instance.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Repository Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REPOSITORY_STATUS_REVISION` | `lore_repository_status_revision_event_data_t` | Emitted with current and staged revision info |
/// | `LORE_EVENT_REPOSITORY_STATUS_FILE` | `lore_repository_status_file_event_data_t` | Emitted for each file with pending changes, conflict status, or untracked status |
/// | `LORE_EVENT_PATH_IGNORE` | `lore_path_ignore_event_data_t` | Emitted for each path excluded by ignore rules |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_status_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryStatusArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRepositoryStoreImmutableQueryArgs =
    crate::repository::LoreRepositoryStoreImmutableQueryArgs;

/// Query the repository's immutable fragment store.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Repository Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REPOSITORY_STORE_IMMUTABLE_QUERY` | `lore_repository_store_immutable_query_event_data_t` | Emitted for each fragment entry found in the immutable store |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_store_immutable_query(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryStoreImmutableQueryArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_store_immutable_query`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Repository Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REPOSITORY_STORE_IMMUTABLE_QUERY` | `lore_repository_store_immutable_query_event_data_t` | Emitted for each fragment entry found in the immutable store |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_store_immutable_query_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryStoreImmutableQueryArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRepositoryVerifyStateArgs = crate::repository::LoreRepositoryVerifyStateArgs;
pub type LoreRepositoryVerifyFragmentArgs = crate::repository::LoreRepositoryVerifyFragmentArgs;

/// Verify the integrity of the repository's stored fragments.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Repository Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REPOSITORY_VERIFY_STATE_BEGIN` | `lore_repository_verify_state_begin_event_data_t` | Emitted when verify begins |
/// | `LORE_EVENT_REPOSITORY_VERIFY_STATE_END` | `lore_repository_verify_state_end_event_data_t` | Emitted when verify completes (success or with errors) |
/// | `LORE_EVENT_REPOSITORY_VERIFY_FRAGMENT` | `lore_repository_verify_fragment_event_data_t` | Emitted for each fragment verified in the local store |
/// | `LORE_EVENT_REPOSITORY_VERIFY_FRAGMENT_REMOTE` | `lore_repository_verify_fragment_remote_event_data_t` | Emitted for each fragment verified against the remote store |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_verify_state(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryVerifyStateArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_verify_state`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Repository Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REPOSITORY_VERIFY_STATE_BEGIN` | `lore_repository_verify_state_begin_event_data_t` | Emitted when verify begins |
/// | `LORE_EVENT_REPOSITORY_VERIFY_STATE_END` | `lore_repository_verify_state_end_event_data_t` | Emitted when verify completes (success or with errors) |
/// | `LORE_EVENT_REPOSITORY_VERIFY_FRAGMENT` | `lore_repository_verify_fragment_event_data_t` | Emitted for each fragment verified in the local store |
/// | `LORE_EVENT_REPOSITORY_VERIFY_FRAGMENT_REMOTE` | `lore_repository_verify_fragment_remote_event_data_t` | Emitted for each fragment verified against the remote store |
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_verify_state_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryVerifyStateArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionCommitArgs = crate::revision::LoreRevisionCommitArgs;

/// Commit staged files to create a new revision.
///
/// A cancel stops the call before it records that it publishes the revision it commits, as
/// `lore_cancel` describes, and the call completes with `LORE_ERROR_CODE_CANCELLED`. The call stops
/// while it waits for another call or process to let go of the instance or of one of its stores,
/// before it first loads the staged and current revisions and again before it loads the revisions
/// it commits, before each staged entry of the working tree it reads, before each file it stores
/// and between the fragments of a large one, before it computes the addresses of the directories,
/// before each change whose history it records from a parent, before it reads a merge's second
/// parent to record the history it holds, before each directory of a merge it compares with its
/// second parent to record a file's history, and before it stores the revision's tree. A call
/// that first finishes a commit an earlier process left interrupted also stops while it reads what
/// that commit left; once it writes, it finishes that commit first. The files and fragments in
/// flight are stored to their end first. A stopped call leaves the current revision, the staged
/// changes and the branch's latest as they were, or as the interrupted commit it finished leaves
/// them. The stores can hold fragments, trees, metadata and a revision that nothing refers to, and
/// the fragments can be on the remote. The copies a merge left beside a resolved file can be
/// removed. A linked repository whose revision the call committed, and announced with
/// `LORE_EVENT_REVISION_COMMIT_REVISION`, has its branch moved back to the latest it replaced,
/// unless another writer moved it since: its revision stays in the store, the modified times
/// recorded for its files stay, and its other mounts can show its files. Once the call records that
/// it publishes its revision, it takes no cancel and completes with its own status: it stores the
/// branch's latest, the current and staged revisions and the modified times, marks the changes left
/// unstaged again, and commits each staged layer, which takes as long as the layers' changes take.
/// A call that commits staged layers alone takes no cancel once it makes the first layer's revision
/// its branch's latest, a call that commits a layer alone once it makes that layer's revision its
/// branch's latest, and a call that commits a link alone once it makes the link's revision its
/// branch's latest, up to the parent's staged changes, the commit of each repository holding a
/// nested link included. These, the files in flight and the waits bound the time from the cancel to
/// `LORE_EVENT_COMPLETE`. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revision Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_COMMIT_BEGIN` | `lore_revision_commit_begin_event_data_t` | Emitted when commit begins fragmenting files |
/// | `LORE_EVENT_REVISION_COMMIT_PROGRESS` | `lore_revision_commit_progress_event_data_t` | Emitted periodically during commit with file processing counts |
/// | `LORE_EVENT_REVISION_COMMIT_END` | `lore_revision_commit_end_event_data_t` | Emitted when commit file processing completes |
/// | `LORE_EVENT_REVISION_COMMIT_REVISION` | `lore_revision_commit_revision_event_data_t` | Emitted with the committed revision details (hash, branch, parents) |
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for each metadata entry of the committed revision |
/// | `LORE_EVENT_FRAGMENT_WRITE` | `lore_fragment_write_event_data_t` | Emitted for each fragment written or deduplicated |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_commit(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionCommitArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_revision_commit`.
///
/// A cancel stops the call before it records that it publishes the revision it commits, as
/// `lore_cancel` describes, and the call completes with `LORE_ERROR_CODE_CANCELLED`. The call stops
/// while it waits for another call or process to let go of the instance or of one of its stores,
/// before it first loads the staged and current revisions and again before it loads the revisions
/// it commits, before each staged entry of the working tree it reads, before each file it stores
/// and between the fragments of a large one, before it computes the addresses of the directories,
/// before each change whose history it records from a parent, before it reads a merge's second
/// parent to record the history it holds, before each directory of a merge it compares with its
/// second parent to record a file's history, and before it stores the revision's tree. A call
/// that first finishes a commit an earlier process left interrupted also stops while it reads what
/// that commit left; once it writes, it finishes that commit first. The files and fragments in
/// flight are stored to their end first. A stopped call leaves the current revision, the staged
/// changes and the branch's latest as they were, or as the interrupted commit it finished leaves
/// them. The stores can hold fragments, trees, metadata and a revision that nothing refers to, and
/// the fragments can be on the remote. The copies a merge left beside a resolved file can be
/// removed. A linked repository whose revision the call committed, and announced with
/// `LORE_EVENT_REVISION_COMMIT_REVISION`, has its branch moved back to the latest it replaced,
/// unless another writer moved it since: its revision stays in the store, the modified times
/// recorded for its files stay, and its other mounts can show its files. Once the call records that
/// it publishes its revision, it takes no cancel and completes with its own status: it stores the
/// branch's latest, the current and staged revisions and the modified times, marks the changes left
/// unstaged again, and commits each staged layer, which takes as long as the layers' changes take.
/// A call that commits staged layers alone takes no cancel once it makes the first layer's revision
/// its branch's latest, a call that commits a layer alone once it makes that layer's revision its
/// branch's latest, and a call that commits a link alone once it makes the link's revision its
/// branch's latest, up to the parent's staged changes, the commit of each repository holding a
/// nested link included. These, the files in flight and the waits bound the time from the cancel to
/// `LORE_EVENT_COMPLETE`. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revision Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_COMMIT_BEGIN` | `lore_revision_commit_begin_event_data_t` | Emitted when commit begins fragmenting files |
/// | `LORE_EVENT_REVISION_COMMIT_PROGRESS` | `lore_revision_commit_progress_event_data_t` | Emitted periodically during commit with file processing counts |
/// | `LORE_EVENT_REVISION_COMMIT_END` | `lore_revision_commit_end_event_data_t` | Emitted when commit file processing completes |
/// | `LORE_EVENT_REVISION_COMMIT_REVISION` | `lore_revision_commit_revision_event_data_t` | Emitted with the committed revision details (hash, branch, parents) |
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for each metadata entry of the committed revision |
/// | `LORE_EVENT_FRAGMENT_WRITE` | `lore_fragment_write_event_data_t` | Emitted for each fragment written or deduplicated |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_commit_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionCommitArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionAmendArgs = crate::revision::LoreRevisionAmendArgs;

/// Amend the most recent revision with updated metadata.
///
/// Where the branch's local latest is a revision other than the current revision, the call fails
/// with `LORE_ERROR_CODE_BRANCH_ADVANCED` before it writes anything of its own, unless the global
/// `force` argument is set, which replaces that latest with the amended revision.
///
/// A cancel stops the call before it loads the revision it amends, as `lore_cancel` describes, and
/// the call completes with `LORE_ERROR_CODE_CANCELLED`. The call also stops while it waits for
/// another call or process to let go of the instance or of one of its stores, and, where it first
/// finishes a commit an earlier process left interrupted, while it reads what that commit left;
/// once it writes, it finishes that commit first. A stopped call leaves the current revision, the
/// branch's latest and its message as they were, or as the interrupted commit it finished leaves
/// them, having written nothing of its own. Once the call records that it publishes the amended
/// revision, it takes no cancel and completes with its own status. On a virtual instance the call
/// does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revision Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_COMMIT_REVISION` | `lore_revision_commit_revision_event_data_t` | Emitted with the amended revision details |
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for each metadata entry of the amended revision |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_amend(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionAmendArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_revision_amend`.
///
/// Where the branch's local latest is a revision other than the current revision, the call fails
/// with `LORE_ERROR_CODE_BRANCH_ADVANCED` before it writes anything of its own, unless the global
/// `force` argument is set, which replaces that latest with the amended revision.
///
/// A cancel stops the call before it loads the revision it amends, as `lore_cancel` describes, and
/// the call completes with `LORE_ERROR_CODE_CANCELLED`. The call also stops while it waits for
/// another call or process to let go of the instance or of one of its stores, and, where it first
/// finishes a commit an earlier process left interrupted, while it reads what that commit left;
/// once it writes, it finishes that commit first. A stopped call leaves the current revision, the
/// branch's latest and its message as they were, or as the interrupted commit it finished leaves
/// them, having written nothing of its own. Once the call records that it publishes the amended
/// revision, it takes no cancel and completes with its own status. On a virtual instance the call
/// does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revision Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_COMMIT_REVISION` | `lore_revision_commit_revision_event_data_t` | Emitted with the amended revision details |
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for each metadata entry of the amended revision |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_amend_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionAmendArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionInfoArgs = crate::revision::LoreRevisionInfoArgs;

/// Retrieve metadata and delta information about a specific revision.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call or process to let go
/// of the instance or of one of its stores, and while it waits for the connection to the remote to
/// be established, at the open of the instance or before a lookup of a revision or a branch on the
/// remote. It stops while a lookup on the remote waits to be sent again: after the remote asked it
/// to slow down, and while the connection to the remote reconnects, waiting for another reconnect
/// or between its connect attempts. It also stops before the next revision it walks back through,
/// the next round of the comparison of a branch's local and remote latest, or the next change it
/// reports. A connect the call waited for runs to its end without it, and a later call takes the
/// connection it established. A reconnect the call stops leaves the connection as it was, and a
/// later request on it that fails reconnects; one it waits for in another call goes on. The reads
/// of the stores, which wait for the connection where they need the remote, the requests to the
/// remote up to that point, a connect attempt of a reconnect in flight, which ends within 10
/// seconds, the request sent again on the connection it makes, and the other requests already under
/// way on the client the reconnect updates, which that update waits for, finish first, which bounds
/// the time from the cancel to `LORE_EVENT_COMPLETE`, and so does an upgrade the call makes of a
/// local store an earlier release created, which runs to its end. Events sent before the cancel are
/// still delivered. Apart from that connection, the call changes nothing a later call can observe,
/// and neither does a cancel.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revision Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_INFO` | `lore_revision_info_event_data_t` | Emitted with revision metadata (hash, branch, parents, file count, etc.) |
/// | `LORE_EVENT_REVISION_INFO_DELTA` | `lore_revision_info_delta_event_data_t` | Emitted with delta information between revision and its parent (when delta=true) |
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for each metadata key/value of the revision (when metadata=true) |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_info(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionInfoArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_revision_info`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call or process to let go
/// of the instance or of one of its stores, and while it waits for the connection to the remote to
/// be established, at the open of the instance or before a lookup of a revision or a branch on the
/// remote. It stops while a lookup on the remote waits to be sent again: after the remote asked it
/// to slow down, and while the connection to the remote reconnects, waiting for another reconnect
/// or between its connect attempts. It also stops before the next revision it walks back through,
/// the next round of the comparison of a branch's local and remote latest, or the next change it
/// reports. A connect the call waited for runs to its end without it, and a later call takes the
/// connection it established. A reconnect the call stops leaves the connection as it was, and a
/// later request on it that fails reconnects; one it waits for in another call goes on. The reads
/// of the stores, which wait for the connection where they need the remote, the requests to the
/// remote up to that point, a connect attempt of a reconnect in flight, which ends within 10
/// seconds, the request sent again on the connection it makes, and the other requests already under
/// way on the client the reconnect updates, which that update waits for, finish first, which bounds
/// the time from the cancel to `LORE_EVENT_COMPLETE`, and so does an upgrade the call makes of a
/// local store an earlier release created, which runs to its end. Events sent before the cancel are
/// still delivered. Apart from that connection, the call changes nothing a later call can observe,
/// and neither does a cancel.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revision Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_INFO` | `lore_revision_info_event_data_t` | Emitted with revision metadata (hash, branch, parents, file count, etc.) |
/// | `LORE_EVENT_REVISION_INFO_DELTA` | `lore_revision_info_delta_event_data_t` | Emitted with delta information between revision and its parent (when delta=true) |
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for each metadata key/value of the revision (when metadata=true) |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_info_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionInfoArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionDiffArgs = crate::revision::LoreRevisionDiffArgs;

/// Show files that differ between two revisions.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revision Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_DIFF_FILE` | `lore_revision_diff_file_event_data_t` | Emitted for each file that differs between the two revisions |
/// | `LORE_EVENT_FILE_DIFF` | `lore_file_diff_event_data_t` | Emitted after a file's `LORE_EVENT_REVISION_DIFF_FILE` with its patch, when `file_diff` is set and the file has a patch |
/// | `LORE_EVENT_REVISION_RESOLVE` | `lore_revision_resolve_event_data_t` | Emitted when resolving a revision number |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_diff(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionDiffArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_revision_diff`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revision Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_DIFF_FILE` | `lore_revision_diff_file_event_data_t` | Emitted for each file that differs between the two revisions |
/// | `LORE_EVENT_FILE_DIFF` | `lore_file_diff_event_data_t` | Emitted after a file's `LORE_EVENT_REVISION_DIFF_FILE` with its patch, when `file_diff` is set and the file has a patch |
/// | `LORE_EVENT_REVISION_RESOLVE` | `lore_revision_resolve_event_data_t` | Emitted when resolving a revision number |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_diff_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionDiffArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionFindArgs = crate::revision::LoreRevisionFindArgs;

/// Find a revision by metadata or revision number.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revision Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_FIND` | `lore_revision_find_event_data_t` | Emitted when a matching revision is found (exact or partial match) |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_find(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionFindArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_revision_find`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revision Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_FIND` | `lore_revision_find_event_data_t` | Emitted when a matching revision is found (exact or partial match) |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_find_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionFindArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionHistoryArgs = crate::revision::LoreRevisionHistoryArgs;

/// Retrieve the revision history of the current branch.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revision Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_HISTORY` | `lore_revision_history_event_data_t` | Emitted once with summary info before entries stream |
/// | `LORE_EVENT_REVISION_HISTORY_ENTRY` | `lore_revision_history_entry_event_data_t` | Emitted for each revision in the history |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_history(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionHistoryArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_revision_history`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revision Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_HISTORY` | `lore_revision_history_event_data_t` | Emitted once with summary info before entries stream |
/// | `LORE_EVENT_REVISION_HISTORY_ENTRY` | `lore_revision_history_entry_event_data_t` | Emitted for each revision in the history |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_history_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionHistoryArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionRestoreArgs = crate::revision::LoreRevisionRestoreArgs;

/// Restore the working directory to a previously committed revision.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revision Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_RESTORE_FILE_BEGIN` | `lore_revision_restore_file_begin_event_data_t` | Emitted when restore starts processing files |
/// | `LORE_EVENT_REVISION_RESTORE_FILE` | `lore_revision_restore_file_event_data_t` | Emitted for each file being restored |
/// | `LORE_EVENT_REVISION_RESTORE_FILE_END` | `lore_revision_restore_file_end_event_data_t` | Emitted when file processing completes |
/// | `LORE_EVENT_REVISION_RESTORE_FRAGMENT_BEGIN` | `lore_revision_restore_fragment_begin_event_data_t` | Emitted when fragment download begins for a file |
/// | `LORE_EVENT_REVISION_RESTORE_FRAGMENT_PROGRESS` | `lore_revision_restore_fragment_progress_event_data_t` | Emitted periodically during fragment download |
/// | `LORE_EVENT_REVISION_RESTORE_FRAGMENT_END` | `lore_revision_restore_fragment_end_event_data_t` | Emitted when fragment download completes |
/// | `LORE_EVENT_REVISION_RESTORE_REVISION` | `lore_revision_restore_revision_event_data_t` | Emitted with the restored revision details |
/// | `LORE_EVENT_REVISION_RESTORE_SYNC_BEGIN` | `lore_revision_restore_sync_begin_event_data_t` | Emitted when starting to apply the changes on the target state |
/// | `LORE_EVENT_REVISION_RESTORE_SYNC_END` | `lore_revision_restore_sync_end_event_data_t` | Emitted after applying the changes on the target state is complete |
/// | `LORE_EVENT_REVISION_COMMIT_BEGIN` | `lore_revision_commit_begin_event_data_t` | Emitted when auto-commit of restored revision starts |
/// | `LORE_EVENT_REVISION_COMMIT_PROGRESS` | `lore_revision_commit_progress_event_data_t` | Emitted during auto-commit |
/// | `LORE_EVENT_REVISION_COMMIT_END` | `lore_revision_commit_end_event_data_t` | Emitted when auto-commit completes |
/// | `LORE_EVENT_REVISION_COMMIT_REVISION` | `lore_revision_commit_revision_event_data_t` | Emitted with the committed restored revision |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted during changes realization |
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for metadata of the restored revision |
/// | `LORE_EVENT_FRAGMENT_WRITE` | `lore_fragment_write_event_data_t` | Emitted for fragments written during restore commit |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_restore(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionRestoreArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_revision_restore`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revision Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_RESTORE_FILE_BEGIN` | `lore_revision_restore_file_begin_event_data_t` | Emitted when restore starts processing files |
/// | `LORE_EVENT_REVISION_RESTORE_FILE` | `lore_revision_restore_file_event_data_t` | Emitted for each file being restored |
/// | `LORE_EVENT_REVISION_RESTORE_FILE_END` | `lore_revision_restore_file_end_event_data_t` | Emitted when file processing completes |
/// | `LORE_EVENT_REVISION_RESTORE_FRAGMENT_BEGIN` | `lore_revision_restore_fragment_begin_event_data_t` | Emitted when fragment download begins for a file |
/// | `LORE_EVENT_REVISION_RESTORE_FRAGMENT_PROGRESS` | `lore_revision_restore_fragment_progress_event_data_t` | Emitted periodically during fragment download |
/// | `LORE_EVENT_REVISION_RESTORE_FRAGMENT_END` | `lore_revision_restore_fragment_end_event_data_t` | Emitted when fragment download completes |
/// | `LORE_EVENT_REVISION_RESTORE_REVISION` | `lore_revision_restore_revision_event_data_t` | Emitted with the restored revision details |
/// | `LORE_EVENT_REVISION_RESTORE_SYNC_BEGIN` | `lore_revision_restore_sync_begin_event_data_t` | Emitted when sync begins |
/// | `LORE_EVENT_REVISION_RESTORE_SYNC_END` | `lore_revision_restore_sync_end_event_data_t` | Emitted when sync completes |
/// | `LORE_EVENT_REVISION_COMMIT_BEGIN` | `lore_revision_commit_begin_event_data_t` | Emitted when auto-commit of restored revision starts |
/// | `LORE_EVENT_REVISION_COMMIT_PROGRESS` | `lore_revision_commit_progress_event_data_t` | Emitted during auto-commit |
/// | `LORE_EVENT_REVISION_COMMIT_END` | `lore_revision_commit_end_event_data_t` | Emitted when auto-commit completes |
/// | `LORE_EVENT_REVISION_COMMIT_REVISION` | `lore_revision_commit_revision_event_data_t` | Emitted with the committed restored revision |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted during changes realization |
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for metadata of the restored revision |
/// | `LORE_EVENT_FRAGMENT_WRITE` | `lore_fragment_write_event_data_t` | Emitted for fragments written during restore commit |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_restore_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionRestoreArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionMetadataClearArgs = crate::revision::LoreRevisionMetadataClearArgs;

/// Clear all metadata from the current revision.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revision Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_METADATA_CLEAR_REVISION` | `lore_metadata_clear_revision_event_data_t` | Emitted when metadata has been cleared for the current revision |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_metadata_clear(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionMetadataClearArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_revision_metadata_clear`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revision Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_METADATA_CLEAR_REVISION` | `lore_metadata_clear_revision_event_data_t` | Emitted when metadata has been cleared for the current revision |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_metadata_clear_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionMetadataClearArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionMetadataGetArgs = crate::revision::LoreRevisionMetadataGetArgs;

/// Get a specific metadata key/value pair from the current revision.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revision Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted with the requested key/value for the revision |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_metadata_get(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionMetadataGetArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_revision_metadata_get`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revision Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted with the requested key/value for the revision |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_metadata_get_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionMetadataGetArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionMetadataListArgs = crate::revision::LoreRevisionMetadataListArgs;

/// List all metadata key/value pairs associated with the current revision.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revision Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for each metadata key/value associated with the revision |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_metadata_list(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionMetadataListArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_revision_metadata_list`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revision Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for each metadata key/value associated with the revision |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_metadata_list_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionMetadataListArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionMetadataSetArgs = crate::revision::LoreRevisionMetadataSetArgs;

/// Set a metadata key/value pair on the current revision.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_metadata_set(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionMetadataSetArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_revision_metadata_set`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_metadata_set_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionMetadataSetArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionSyncArgs = crate::revision::LoreRevisionSyncArgs;

/// Synchronize the working directory to a target revision, optionally merging divergent branches.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call or process to let go
/// of the instance or of one of its stores, for the connection to the remote as it opens the
/// instance and as it reads from the remote a branch the local store holds no record of, and for a
/// request to the remote to be sent again. It also stops in the walks of the history, of the two
/// revisions and of the dependencies of its root files, before it sends
/// `LORE_EVENT_REVISION_SYNC_TARGET`, before each change it checks against the working tree and
/// each directory of the working tree it reads, between two deletes, before each change it writes
/// and each entry of a link's tree it clones, between two fragments of a file it writes, and once
/// more after its last change. Where the local and the remote latest have diverged and it merges
/// them, it also stops before the merge, before the merge records the dirty marks it carries, in
/// the merge's reads of the branch and the history and in its three-way diff, and once just before
/// it applies the merge.
///
/// A stopped call leaves the anchor's branch and revision, the staged changes, the view file, the
/// latest of each branch with its status, and each layer's revision as they were. It removes the
/// modified-time record of each file it deleted and records none, so a status with scan measures
/// each file it wrote by its content. The working tree lies between the two revisions: deletes come
/// first, so a path both revisions hold can be missing, a moved file can hold its earlier content at
/// its new path, a directory can be left emptied, a link's mount can stand between its two pins,
/// and with a view change the tree can be partly under the new view. Each file the call wrote is
/// whole, except a file of several fragments whose write the cancel stopped: it keeps its earlier
/// content and modified-time record and its temporary file is removed, and with direct write it can
/// be left part written.
/// `LORE_EVENT_REVISION_SYNC_TARGET`, where sent, names the revision the call was carrying the
/// working tree to.
///
/// Where it merges, a stopped call leaves the working tree as it was. Where the staged changes hold
/// dirty marks alone, the merge first records those marks, and a stop after that leaves the record,
/// as a merge that fails there does.
///
/// Once past its stop after its last change, and where it has no change to make, the call runs to
/// its end and completes with its own status: it records each layer, carried in full, the anchor,
/// the modified times, the staged changes, the view file, and the latest of the branch and of each
/// link it moves. That stretch grows with the layers, the files written, the paths marked dirty and
/// the links, 8 levels deep at most. It and the writes in flight, up to 10,000 files and 100 more
/// of a link it clones, and the fragments of each, bound the time from the cancel to
/// `LORE_EVENT_COMPLETE`. Where it merges, the call runs to its end from the merge's apply on and
/// completes with its own status: it writes the working tree and the staged changes and commits the
/// merge unless it stops on conflicts; the changes merged and the files committed bound that
/// stretch. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Sync Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_SYNC_TARGET` | `lore_revision_sync_target_event_data_t` | Emitted once after resolving the target revision with source/target revision info, branch, and remote URL |
/// | `LORE_EVENT_REVISION_SYNC_FILE` | `lore_revision_sync_file_event_data_t` | Emitted for each file deleted, modified, added, or merged during sync |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted periodically during file realization and once at completion with cumulative update/delete/automerge/conflict counts |
/// | `LORE_EVENT_REVISION_SYNC_REVISION` | `lore_revision_sync_revision_event_data_t` | Emitted once at the end with the resulting revision, branch, and merge/conflict flags |
/// | `LORE_EVENT_REVISION_RESOLVE` | `lore_revision_resolve_event_data_t` | Emitted when resolving a revision number |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted for each path excluded by view or ignore filters |
/// | `LORE_EVENT_BRANCH_MERGE_START_BEGIN` | `lore_branch_merge_start_begin_event_data_t` | Emitted when an auto-merge is initiated (diverged branches) |
/// | `LORE_EVENT_BRANCH_MERGE_START_END` | `lore_branch_merge_start_end_event_data_t` | Emitted when the auto-merge operation completes |
/// | `LORE_EVENT_BRANCH_MERGE_CONFLICT_FILE` | `lore_branch_merge_conflict_file_event_data_t` | Emitted for each file with an unresolved merge conflict |
/// | `LORE_EVENT_REVISION_COMMIT_BEGIN` | `lore_revision_commit_begin_event_data_t` | Emitted when auto-merge auto-commits (no conflicts) |
/// | `LORE_EVENT_REVISION_COMMIT_PROGRESS` | `lore_revision_commit_progress_event_data_t` | Emitted during auto-commit |
/// | `LORE_EVENT_REVISION_COMMIT_END` | `lore_revision_commit_end_event_data_t` | Emitted when auto-commit completes |
/// | `LORE_EVENT_REVISION_COMMIT_REVISION` | `lore_revision_commit_revision_event_data_t` | Emitted with the committed merge revision |
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for metadata of the auto-merge commit |
/// | `LORE_EVENT_FRAGMENT_WRITE` | `lore_fragment_write_event_data_t` | Emitted for each fragment written during auto-merge commit |
/// | `LORE_EVENT_FILE_STAGE_FILE` | `lore_file_stage_file_event_data_t` | Emitted for each file staged for deletion during merge realization |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_sync(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionSyncArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_revision_sync`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call or process to let go
/// of the instance or of one of its stores, for the connection to the remote as it opens the
/// instance and as it reads from the remote a branch the local store holds no record of, and for a
/// request to the remote to be sent again. It also stops in the walks of the history, of the two
/// revisions and of the dependencies of its root files, before it sends
/// `LORE_EVENT_REVISION_SYNC_TARGET`, before each change it checks against the working tree and
/// each directory of the working tree it reads, between two deletes, before each change it writes
/// and each entry of a link's tree it clones, between two fragments of a file it writes, and once
/// more after its last change. Where the local and the remote latest have diverged and it merges
/// them, it also stops before the merge, before the merge records the dirty marks it carries, in
/// the merge's reads of the branch and the history and in its three-way diff, and once just before
/// it applies the merge.
///
/// A stopped call leaves the anchor's branch and revision, the staged changes, the view file, the
/// latest of each branch with its status, and each layer's revision as they were. It removes the
/// modified-time record of each file it deleted and records none, so a status with scan measures
/// each file it wrote by its content. The working tree lies between the two revisions: deletes come
/// first, so a path both revisions hold can be missing, a moved file can hold its earlier content at
/// its new path, a directory can be left emptied, a link's mount can stand between its two pins,
/// and with a view change the tree can be partly under the new view. Each file the call wrote is
/// whole, except a file of several fragments whose write the cancel stopped: it keeps its earlier
/// content and modified-time record and its temporary file is removed, and with direct write it can
/// be left part written.
/// `LORE_EVENT_REVISION_SYNC_TARGET`, where sent, names the revision the call was carrying the
/// working tree to.
///
/// Where it merges, a stopped call leaves the working tree as it was. Where the staged changes hold
/// dirty marks alone, the merge first records those marks, and a stop after that leaves the record,
/// as a merge that fails there does.
///
/// Once past its stop after its last change, and where it has no change to make, the call runs to
/// its end and completes with its own status: it records each layer, carried in full, the anchor,
/// the modified times, the staged changes, the view file, and the latest of the branch and of each
/// link it moves. That stretch grows with the layers, the files written, the paths marked dirty and
/// the links, 8 levels deep at most. It and the writes in flight, up to 10,000 files and 100 more
/// of a link it clones, and the fragments of each, bound the time from the cancel to
/// `LORE_EVENT_COMPLETE`. Where it merges, the call runs to its end from the merge's apply on and
/// completes with its own status: it writes the working tree and the staged changes and commits the
/// merge unless it stops on conflicts; the changes merged and the files committed bound that
/// stretch. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Sync Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_SYNC_TARGET` | `lore_revision_sync_target_event_data_t` | Emitted once after resolving the target revision with source/target revision info, branch, and remote URL |
/// | `LORE_EVENT_REVISION_SYNC_FILE` | `lore_revision_sync_file_event_data_t` | Emitted for each file deleted, modified, added, or merged during sync |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted periodically during file realization and once at completion with cumulative update/delete/automerge/conflict counts |
/// | `LORE_EVENT_REVISION_SYNC_REVISION` | `lore_revision_sync_revision_event_data_t` | Emitted once at the end with the resulting revision, branch, and merge/conflict flags |
/// | `LORE_EVENT_REVISION_RESOLVE` | `lore_revision_resolve_event_data_t` | Emitted when resolving a revision number |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted for each path excluded by view or ignore filters |
/// | `LORE_EVENT_BRANCH_MERGE_START_BEGIN` | `lore_branch_merge_start_begin_event_data_t` | Emitted when an auto-merge is initiated (diverged branches) |
/// | `LORE_EVENT_BRANCH_MERGE_START_END` | `lore_branch_merge_start_end_event_data_t` | Emitted when the auto-merge operation completes |
/// | `LORE_EVENT_BRANCH_MERGE_CONFLICT_FILE` | `lore_branch_merge_conflict_file_event_data_t` | Emitted for each file with an unresolved merge conflict |
/// | `LORE_EVENT_REVISION_COMMIT_BEGIN` | `lore_revision_commit_begin_event_data_t` | Emitted when auto-merge auto-commits (no conflicts) |
/// | `LORE_EVENT_REVISION_COMMIT_PROGRESS` | `lore_revision_commit_progress_event_data_t` | Emitted during auto-commit |
/// | `LORE_EVENT_REVISION_COMMIT_END` | `lore_revision_commit_end_event_data_t` | Emitted when auto-commit completes |
/// | `LORE_EVENT_REVISION_COMMIT_REVISION` | `lore_revision_commit_revision_event_data_t` | Emitted with the committed merge revision |
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for metadata of the auto-merge commit |
/// | `LORE_EVENT_FRAGMENT_WRITE` | `lore_fragment_write_event_data_t` | Emitted for each fragment written during auto-merge commit |
/// | `LORE_EVENT_FILE_STAGE_FILE` | `lore_file_stage_file_event_data_t` | Emitted for each file staged for deletion during merge realization |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_sync_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionSyncArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionBisectArgs = crate::revision::LoreRevisionBisectArgs;

/// Take one step of a bisect between two revisions, synchronizing the working directory to the
/// revision halfway between them.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Bisect Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_BISECT` | `lore_revision_bisect_event_data_t` | Emitted once the working directory is synchronized to the selected revision, with the revision numbers of the range and whether the search is done |
///
/// ## Sync Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_SYNC_TARGET` | `lore_revision_sync_target_event_data_t` | Emitted once after resolving the selected revision |
/// | `LORE_EVENT_REVISION_SYNC_FILE` | `lore_revision_sync_file_event_data_t` | Emitted for each file deleted, modified, added, or merged during sync |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted periodically during file realization and once at completion |
/// | `LORE_EVENT_REVISION_SYNC_REVISION` | `lore_revision_sync_revision_event_data_t` | Emitted once at the end with the resulting revision |
/// | `LORE_EVENT_REVISION_RESOLVE` | `lore_revision_resolve_event_data_t` | Emitted when resolving a revision |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted for each path excluded by view or ignore filters |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_bisect(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionBisectArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_revision_bisect`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Bisect Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_BISECT` | `lore_revision_bisect_event_data_t` | Emitted once the working directory is synchronized to the selected revision, with the revision numbers of the range and whether the search is done |
///
/// ## Sync Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_SYNC_TARGET` | `lore_revision_sync_target_event_data_t` | Emitted once after resolving the selected revision |
/// | `LORE_EVENT_REVISION_SYNC_FILE` | `lore_revision_sync_file_event_data_t` | Emitted for each file deleted, modified, added, or merged during sync |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted periodically during file realization and once at completion |
/// | `LORE_EVENT_REVISION_SYNC_REVISION` | `lore_revision_sync_revision_event_data_t` | Emitted once at the end with the resulting revision |
/// | `LORE_EVENT_REVISION_RESOLVE` | `lore_revision_resolve_event_data_t` | Emitted when resolving a revision |
/// | `LORE_EVENT_FILTER_EXCLUDE` | `lore_filter_exclude_event_data_t` | Emitted for each path excluded by view or ignore filters |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_bisect_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionBisectArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionCherryPickArgs = crate::revision::LoreRevisionCherryPickArgs;

/// Cherry-pick a revision onto the current branch, applying its changes to the working tree.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads that resolve the revision, in the three-way diff that comes before it applies
/// the cherry-pick, and once just before the apply. Stopped there, the working tree and the staged
/// changes stay as they were, and a `LORE_EVENT_CHERRY_PICK_START_BEGIN` event it sent names a
/// cherry-pick it did not apply. Where the staged changes hold dirty marks alone, the call records
/// those marks for the commit of the cherry-pick before its three-way diff, and a stop after that
/// leaves the record, which only a commit on the same revision with no second parent uses to mark
/// those paths dirty again; a cherry-pick that fails there, or a process killed there, leaves it
/// too. The reads in flight finish first, which bounds the time from the cancel to
/// `LORE_EVENT_COMPLETE`. From the apply to the end of the call it takes no cancel: it checks and
/// writes the working tree, stores the staged changes, and commits the cherry-pick unless
/// `no_commit` is set or it stops on conflicts, which the changes applied and the files committed
/// bound. Events sent before the cancel are still delivered. On a virtual instance the call does
/// not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Cherry-Pick Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_CHERRY_PICK_START_BEGIN` | `lore_cherry_pick_start_begin_event_data_t` | Emitted when cherry-pick begins, includes picked revision info |
/// | `LORE_EVENT_CHERRY_PICK_START_END` | `lore_cherry_pick_start_end_event_data_t` | Emitted when cherry-pick completes, includes conflict flag |
/// | `LORE_EVENT_CHERRY_PICK_CONFLICT_FILE` | `lore_cherry_pick_conflict_file_event_data_t` | Emitted for each file with an unresolved cherry-pick conflict |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted while the picked changes are applied |
/// | `LORE_EVENT_REVISION_SYNC_FILE` | `lore_revision_sync_file_event_data_t` | Emitted for each file modified during cherry-pick realization |
/// | `LORE_EVENT_FILE_STAGE_FILE` | `lore_file_stage_file_event_data_t` | Emitted for each file staged for deletion during cherry-pick |
/// | `LORE_EVENT_REVISION_COMMIT_BEGIN` | `lore_revision_commit_begin_event_data_t` | Emitted when auto-commit starts (no conflicts) |
/// | `LORE_EVENT_REVISION_COMMIT_PROGRESS` | `lore_revision_commit_progress_event_data_t` | Emitted during auto-commit |
/// | `LORE_EVENT_REVISION_COMMIT_END` | `lore_revision_commit_end_event_data_t` | Emitted when auto-commit completes |
/// | `LORE_EVENT_REVISION_COMMIT_REVISION` | `lore_revision_commit_revision_event_data_t` | Emitted with the committed cherry-pick revision |
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for metadata of the auto-commit |
/// | `LORE_EVENT_FRAGMENT_WRITE` | `lore_fragment_write_event_data_t` | Emitted for fragments written during auto-commit |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_cherry_pick(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionCherryPickArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_revision_cherry_pick`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads that resolve the revision, in the three-way diff that comes before it applies
/// the cherry-pick, and once just before the apply. Stopped there, the working tree and the staged
/// changes stay as they were, and a `LORE_EVENT_CHERRY_PICK_START_BEGIN` event it sent names a
/// cherry-pick it did not apply. Where the staged changes hold dirty marks alone, the call records
/// those marks for the commit of the cherry-pick before its three-way diff, and a stop after that
/// leaves the record, which only a commit on the same revision with no second parent uses to mark
/// those paths dirty again; a cherry-pick that fails there, or a process killed there, leaves it
/// too. The reads in flight finish first, which bounds the time from the cancel to
/// `LORE_EVENT_COMPLETE`. From the apply to the end of the call it takes no cancel: it checks and
/// writes the working tree, stores the staged changes, and commits the cherry-pick unless
/// `no_commit` is set or it stops on conflicts, which the changes applied and the files committed
/// bound. Events sent before the cancel are still delivered. On a virtual instance the call does
/// not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Cherry-Pick Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_CHERRY_PICK_START_BEGIN` | `lore_cherry_pick_start_begin_event_data_t` | Emitted when cherry-pick begins, includes picked revision info |
/// | `LORE_EVENT_CHERRY_PICK_START_END` | `lore_cherry_pick_start_end_event_data_t` | Emitted when cherry-pick completes, includes conflict flag |
/// | `LORE_EVENT_CHERRY_PICK_CONFLICT_FILE` | `lore_cherry_pick_conflict_file_event_data_t` | Emitted for each file with an unresolved cherry-pick conflict |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted while the picked changes are applied |
/// | `LORE_EVENT_REVISION_SYNC_FILE` | `lore_revision_sync_file_event_data_t` | Emitted for each file modified during cherry-pick realization |
/// | `LORE_EVENT_FILE_STAGE_FILE` | `lore_file_stage_file_event_data_t` | Emitted for each file staged for deletion during cherry-pick |
/// | `LORE_EVENT_REVISION_COMMIT_BEGIN` | `lore_revision_commit_begin_event_data_t` | Emitted when auto-commit starts (no conflicts) |
/// | `LORE_EVENT_REVISION_COMMIT_PROGRESS` | `lore_revision_commit_progress_event_data_t` | Emitted during auto-commit |
/// | `LORE_EVENT_REVISION_COMMIT_END` | `lore_revision_commit_end_event_data_t` | Emitted when auto-commit completes |
/// | `LORE_EVENT_REVISION_COMMIT_REVISION` | `lore_revision_commit_revision_event_data_t` | Emitted with the committed cherry-pick revision |
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for metadata of the auto-commit |
/// | `LORE_EVENT_FRAGMENT_WRITE` | `lore_fragment_write_event_data_t` | Emitted for fragments written during auto-commit |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_cherry_pick_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionCherryPickArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionRevertArgs = crate::revision::LoreRevisionRevertArgs;

/// Revert a revision, applying its inverse changes to the working tree.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads that resolve the revision, in the three-way diff that comes before it applies
/// the revert, and once just before the apply. Stopped there, the working tree and the staged
/// changes stay as they were, and a `LORE_EVENT_REVERT_START_BEGIN` event it sent names a revert it
/// did not apply. Where the staged changes hold dirty marks alone, the call records those marks for
/// the commit of the revert before its three-way diff, and a stop after that leaves the record,
/// which only a commit on the same revision with no second parent uses to mark those paths dirty
/// again; a revert that fails there, or a process killed there, leaves it too. The reads in flight
/// finish first, which bounds the time from the cancel to `LORE_EVENT_COMPLETE`. From the apply to
/// the end of the call it takes no cancel: it checks and writes the working tree, stores the staged
/// changes, and commits the revert unless `no_commit` is set or it stops on conflicts, which the
/// changes applied and the files committed bound. Events sent before the cancel are still
/// delivered. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revert Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVERT_START_BEGIN` | `lore_revert_start_begin_event_data_t` | Emitted when revert begins, includes target revision info |
/// | `LORE_EVENT_REVERT_START_END` | `lore_revert_start_end_event_data_t` | Emitted when revert completes, includes conflict flag |
/// | `LORE_EVENT_REVERT_CONFLICT_FILE` | `lore_revert_conflict_file_event_data_t` | Emitted for each file with an unresolved revert conflict |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted during apply_diff phase |
/// | `LORE_EVENT_REVISION_SYNC_FILE` | `lore_revision_sync_file_event_data_t` | Emitted for each file modified during revert realization |
/// | `LORE_EVENT_FILE_STAGE_FILE` | `lore_file_stage_file_event_data_t` | Emitted for each file staged for deletion during revert |
/// | `LORE_EVENT_REVISION_COMMIT_BEGIN` | `lore_revision_commit_begin_event_data_t` | Emitted when auto-commit starts (no conflicts) |
/// | `LORE_EVENT_REVISION_COMMIT_PROGRESS` | `lore_revision_commit_progress_event_data_t` | Emitted during auto-commit |
/// | `LORE_EVENT_REVISION_COMMIT_END` | `lore_revision_commit_end_event_data_t` | Emitted when auto-commit completes |
/// | `LORE_EVENT_REVISION_COMMIT_REVISION` | `lore_revision_commit_revision_event_data_t` | Emitted with the committed revert revision |
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for metadata of the auto-commit |
/// | `LORE_EVENT_FRAGMENT_WRITE` | `lore_fragment_write_event_data_t` | Emitted for fragments written during auto-commit |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_revert(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionRevertArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_revision_revert`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads that resolve the revision, in the three-way diff that comes before it applies
/// the revert, and once just before the apply. Stopped there, the working tree and the staged
/// changes stay as they were, and a `LORE_EVENT_REVERT_START_BEGIN` event it sent names a revert it
/// did not apply. Where the staged changes hold dirty marks alone, the call records those marks for
/// the commit of the revert before its three-way diff, and a stop after that leaves the record,
/// which only a commit on the same revision with no second parent uses to mark those paths dirty
/// again; a revert that fails there, or a process killed there, leaves it too. The reads in flight
/// finish first, which bounds the time from the cancel to `LORE_EVENT_COMPLETE`. From the apply to
/// the end of the call it takes no cancel: it checks and writes the working tree, stores the staged
/// changes, and commits the revert unless `no_commit` is set or it stops on conflicts, which the
/// changes applied and the files committed bound. Events sent before the cancel are still
/// delivered. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revert Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVERT_START_BEGIN` | `lore_revert_start_begin_event_data_t` | Emitted when revert begins, includes target revision info |
/// | `LORE_EVENT_REVERT_START_END` | `lore_revert_start_end_event_data_t` | Emitted when revert completes, includes conflict flag |
/// | `LORE_EVENT_REVERT_CONFLICT_FILE` | `lore_revert_conflict_file_event_data_t` | Emitted for each file with an unresolved revert conflict |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted during apply_diff phase |
/// | `LORE_EVENT_REVISION_SYNC_FILE` | `lore_revision_sync_file_event_data_t` | Emitted for each file modified during revert realization |
/// | `LORE_EVENT_FILE_STAGE_FILE` | `lore_file_stage_file_event_data_t` | Emitted for each file staged for deletion during revert |
/// | `LORE_EVENT_REVISION_COMMIT_BEGIN` | `lore_revision_commit_begin_event_data_t` | Emitted when auto-commit starts (no conflicts) |
/// | `LORE_EVENT_REVISION_COMMIT_PROGRESS` | `lore_revision_commit_progress_event_data_t` | Emitted during auto-commit |
/// | `LORE_EVENT_REVISION_COMMIT_END` | `lore_revision_commit_end_event_data_t` | Emitted when auto-commit completes |
/// | `LORE_EVENT_REVISION_COMMIT_REVISION` | `lore_revision_commit_revision_event_data_t` | Emitted with the committed revert revision |
/// | `LORE_EVENT_METADATA` | `lore_metadata_event_data_t` | Emitted for metadata of the auto-commit |
/// | `LORE_EVENT_FRAGMENT_WRITE` | `lore_fragment_write_event_data_t` | Emitted for fragments written during auto-commit |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_revert_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionRevertArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionRevertAbortArgs = crate::revision::LoreRevisionRevertAbortArgs;

/// Abort an in-progress revert operation and restore the previous state.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads of the merge it aborts, in the diff it reverts where it rolls back no link
/// first, and once just before its first write. Stopped there, it writes nothing: the merge stays
/// in progress as it was. The reads in flight finish first, which bounds the time from the cancel
/// to `LORE_EVENT_COMPLETE`. From its first write to the end of the call it takes no cancel: it
/// restores the working tree, the links and the staged changes, which the files and the links the
/// merge changed bound. Events sent before the cancel are still delivered. On a virtual instance
/// the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revert Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVERT_ABORT_BEGIN` | `lore_revert_abort_begin_event_data_t` | Emitted when revert abort begins |
/// | `LORE_EVENT_REVERT_ABORT_END` | `lore_revert_abort_end_event_data_t` | Emitted when revert abort completes |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted during file realization while reverting |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_revert_abort(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionRevertAbortArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_revision_revert_abort`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads of the merge it aborts, in the diff it reverts where it rolls back no link
/// first, and once just before its first write. Stopped there, it writes nothing: the merge stays
/// in progress as it was. The reads in flight finish first, which bounds the time from the cancel
/// to `LORE_EVENT_COMPLETE`. From its first write to the end of the call it takes no cancel: it
/// restores the working tree, the links and the staged changes, which the files and the links the
/// merge changed bound. Events sent before the cancel are still delivered. On a virtual instance
/// the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revert Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVERT_ABORT_BEGIN` | `lore_revert_abort_begin_event_data_t` | Emitted when revert abort begins |
/// | `LORE_EVENT_REVERT_ABORT_END` | `lore_revert_abort_end_event_data_t` | Emitted when revert abort completes |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted during file realization while reverting |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_revert_abort_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionRevertAbortArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionRevertUnresolveArgs = crate::revision::LoreRevisionRevertUnresolveArgs;

/// Mark conflicting files in a revert operation as unresolved.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops before each path it marks and once before it stores the staged changes. Stopped there,
/// nothing changes: the staged changes stay as they were. Storing the staged changes takes no
/// cancel, and the staged changes bound it. Events sent before the cancel are still delivered. On a
/// virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revert Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVERT_UNRESOLVE_FILE` | `lore_revert_unresolve_file_event_data_t` | Emitted for each path marked as unresolved: each conflict named, and each directory above it that carries a conflict of its own and was marked resolved |
/// | `LORE_EVENT_REVERT_UNRESOLVE_REVISION` | `lore_revert_unresolve_revision_event_data_t` | Emitted with the updated staged revision |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_revert_unresolve(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionRevertUnresolveArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_revision_revert_unresolve`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops before each path it marks and once before it stores the staged changes. Stopped there,
/// nothing changes: the staged changes stay as they were. Storing the staged changes takes no
/// cancel, and the staged changes bound it. Events sent before the cancel are still delivered. On a
/// virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revert Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVERT_UNRESOLVE_FILE` | `lore_revert_unresolve_file_event_data_t` | Emitted for each path marked as unresolved: each conflict named, and each directory above it that carries a conflict of its own and was marked resolved |
/// | `LORE_EVENT_REVERT_UNRESOLVE_REVISION` | `lore_revert_unresolve_revision_event_data_t` | Emitted with the updated staged revision |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_revert_unresolve_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionRevertUnresolveArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionRevertRestartArgs = crate::revision::LoreRevisionRevertRestartArgs;

/// Restart a revert operation, re-materializing files with conflicts.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads of the merge it restarts, in the three-way diff, and once just before its
/// first write, the reset of the conflicting paths it names. Stopped there, it writes nothing: the
/// working tree and the staged changes stay as they were. The reads in flight finish first, which
/// bounds the time from the cancel to `LORE_EVENT_COMPLETE`. From its first write to the end of the
/// call it takes no cancel: it writes the paths it names and stores the staged changes, which those
/// paths bound. Events sent before the cancel are still delivered. On a virtual instance the call
/// does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revert Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVERT_CONFLICT_FILE` | `lore_revert_conflict_file_event_data_t` | Emitted for each file with a remaining revert conflict |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted during file realization |
/// | `LORE_EVENT_REVISION_SYNC_FILE` | `lore_revision_sync_file_event_data_t` | Emitted for each file re-materialized |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_revert_restart(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionRevertRestartArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_revision_revert_restart`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads of the merge it restarts, in the three-way diff, and once just before its
/// first write, the reset of the conflicting paths it names. Stopped there, it writes nothing: the
/// working tree and the staged changes stay as they were. The reads in flight finish first, which
/// bounds the time from the cancel to `LORE_EVENT_COMPLETE`. From its first write to the end of the
/// call it takes no cancel: it writes the paths it names and stores the staged changes, which those
/// paths bound. Events sent before the cancel are still delivered. On a virtual instance the call
/// does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revert Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVERT_CONFLICT_FILE` | `lore_revert_conflict_file_event_data_t` | Emitted for each file with a remaining revert conflict |
/// | `LORE_EVENT_REVISION_SYNC_PROGRESS` | `lore_revision_sync_progress_event_data_t` | Emitted during file realization |
/// | `LORE_EVENT_REVISION_SYNC_FILE` | `lore_revision_sync_file_event_data_t` | Emitted for each file re-materialized |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_revert_restart_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionRevertRestartArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionRevertResolveArgs = crate::revision::LoreRevisionRevertResolveArgs;

/// Resolve a revert conflict by marking conflicting files as resolved.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads of the merge, of the links and of the files it resolves, and once just before
/// its first write. Those reads check each file for conflict markers, and refuse where the call
/// keeps a file of the instance's repository twice, with `LORE_ERROR_CODE_NOT_SUPPORTED`, or where
/// moving the current branch's file from another path to the path resolved, or removing it there
/// where only the working tree holds it, loses local work at that other path, with
/// `LORE_ERROR_CODE_LOCAL_MODIFICATIONS`. Where a direct read doesn't find the current revision's
/// copy of a resolved file, as where the branches recorded the file under different internal
/// identifiers or the current revision lacks it, those reads also compare the current revision with
/// the other side, once, until they find each such copy, and to the end where the current revision
/// lacks one. Where a direct read finds no copy in a side of a file the call keeps, they also walk
/// the directories holding staged changes, once, for another copy of each such file. Stopped there,
/// it resolves nothing: the working tree and the staged changes stay as they were. The reads in
/// flight finish first, which bounds the time from the cancel to `LORE_EVENT_COMPLETE`. From its
/// first write to the end of the call it takes no cancel: it marks each file resolved, moving the
/// current branch's file to the path resolved or removing it, settles the links, marks resolved
/// each directory above the files and link mounts it settles that carries a conflict of its own and
/// holds no conflict left, stores the staged changes and creates the branches of the links on the
/// remote, which the paths named, the links and what is staged below each such directory bound.
/// Events sent before the cancel are still delivered. On a virtual instance the call does not take
/// a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revert Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVERT_RESOLVE_FILE` | `lore_revert_resolve_file_event_data_t` | Emitted for each path marked as resolved: each file, and each directory that carries a conflict of its own, once nothing below it is in conflict |
/// | `LORE_EVENT_REVERT_RESOLVE_REVISION` | `lore_revert_resolve_revision_event_data_t` | Emitted with the updated staged revision |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_revert_resolve(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionRevertResolveArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_revision_revert_resolve`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads of the merge, of the links and of the files it resolves, and once just before
/// its first write. Those reads check each file for conflict markers, and refuse where the call
/// keeps a file of the instance's repository twice, with `LORE_ERROR_CODE_NOT_SUPPORTED`, or where
/// moving the current branch's file from another path to the path resolved, or removing it there
/// where only the working tree holds it, loses local work at that other path, with
/// `LORE_ERROR_CODE_LOCAL_MODIFICATIONS`. Where a direct read doesn't find the current revision's
/// copy of a resolved file, as where the branches recorded the file under different internal
/// identifiers or the current revision lacks it, those reads also compare the current revision with
/// the other side, once, until they find each such copy, and to the end where the current revision
/// lacks one. Where a direct read finds no copy in a side of a file the call keeps, they also walk
/// the directories holding staged changes, once, for another copy of each such file. Stopped there,
/// it resolves nothing: the working tree and the staged changes stay as they were. The reads in
/// flight finish first, which bounds the time from the cancel to `LORE_EVENT_COMPLETE`. From its
/// first write to the end of the call it takes no cancel: it marks each file resolved, moving the
/// current branch's file to the path resolved or removing it, settles the links, marks resolved
/// each directory above the files and link mounts it settles that carries a conflict of its own and
/// holds no conflict left, stores the staged changes and creates the branches of the links on the
/// remote, which the paths named, the links and what is staged below each such directory bound.
/// Events sent before the cancel are still delivered. On a virtual instance the call does not take
/// a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revert Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVERT_RESOLVE_FILE` | `lore_revert_resolve_file_event_data_t` | Emitted for each path marked as resolved: each file, and each directory that carries a conflict of its own, once nothing below it is in conflict |
/// | `LORE_EVENT_REVERT_RESOLVE_REVISION` | `lore_revert_resolve_revision_event_data_t` | Emitted with the updated staged revision |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_revert_resolve_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionRevertResolveArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionRevertResolveMineArgs = crate::revision::LoreRevisionRevertResolveMineArgs;

/// Resolve a revert conflict by accepting the "mine" version of each conflicting file.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads of the paths it resolves and of the side it takes, and once just before its
/// first write. Those reads find what it writes at and beside each path, and refuse where that
/// loses local work, with `LORE_ERROR_CODE_LOCAL_MODIFICATIONS`, or keeps a file of the instance's
/// repository twice, with `LORE_ERROR_CODE_NOT_SUPPORTED`. Where a direct read doesn't find the
/// current revision's copy of a conflicted file, as where the branches recorded the file under
/// different internal identifiers or the current revision lacks it, those reads also compare the
/// current revision with the side it doesn't take, once, until they find each such copy, and to the
/// end where the current revision lacks one. Where a direct read finds no copy in a side of a file
/// it keeps or deletes, those reads also walk the directories holding staged changes, once, for
/// another copy of each such file. Stopped there, it resolves nothing: the working tree and the
/// staged changes stay as they were. The reads in flight finish first, which bounds the time from
/// the cancel to `LORE_EVENT_COMPLETE`. From its first write to the end of the call it takes no
/// cancel: it writes the side it takes over each path, stages the files and directories, not links,
/// that the view leaves out below a directory it puts back, settles the links, marks resolved each
/// directory above the conflicts it settles that carries a conflict of its own and holds no
/// conflict left, and stores the staged changes, which the paths named, the directories it puts
/// back, the links and what is staged below each directory it marks bound. Events sent before the
/// cancel are still delivered. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revert Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVERT_RESOLVE_FILE` | `lore_revert_resolve_file_event_data_t` | Emitted for each directory with a conflict of its own that holds a conflict the resolve settles by keeping "mine", once nothing below it is in conflict; not for the conflicts it settles, nor for a directory it settles whole, which held no conflict below it, or deletes as it empties it |
/// | `LORE_EVENT_REVERT_RESOLVE_REVISION` | `lore_revert_resolve_revision_event_data_t` | Emitted with the updated staged revision |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_revert_resolve_mine(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionRevertResolveMineArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_revision_revert_resolve_mine`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads of the paths it resolves and of the side it takes, and once just before its
/// first write. Those reads find what it writes at and beside each path, and refuse where that
/// loses local work, with `LORE_ERROR_CODE_LOCAL_MODIFICATIONS`, or keeps a file of the instance's
/// repository twice, with `LORE_ERROR_CODE_NOT_SUPPORTED`. Where a direct read doesn't find the
/// current revision's copy of a conflicted file, as where the branches recorded the file under
/// different internal identifiers or the current revision lacks it, those reads also compare the
/// current revision with the side it doesn't take, once, until they find each such copy, and to the
/// end where the current revision lacks one. Where a direct read finds no copy in a side of a file
/// it keeps or deletes, those reads also walk the directories holding staged changes, once, for
/// another copy of each such file. Stopped there, it resolves nothing: the working tree and the
/// staged changes stay as they were. The reads in flight finish first, which bounds the time from
/// the cancel to `LORE_EVENT_COMPLETE`. From its first write to the end of the call it takes no
/// cancel: it writes the side it takes over each path, stages the files and directories, not links,
/// that the view leaves out below a directory it puts back, settles the links, marks resolved each
/// directory above the conflicts it settles that carries a conflict of its own and holds no
/// conflict left, and stores the staged changes, which the paths named, the directories it puts
/// back, the links and what is staged below each directory it marks bound. Events sent before the
/// cancel are still delivered. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revert Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVERT_RESOLVE_FILE` | `lore_revert_resolve_file_event_data_t` | Emitted for each directory with a conflict of its own that holds a conflict the resolve settles by keeping "mine", once nothing below it is in conflict; not for the conflicts it settles, nor for a directory it settles whole, which held no conflict below it, or deletes as it empties it |
/// | `LORE_EVENT_REVERT_RESOLVE_REVISION` | `lore_revert_resolve_revision_event_data_t` | Emitted with the updated staged revision |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_revert_resolve_mine_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionRevertResolveMineArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionRevertResolveTheirsArgs = crate::revision::LoreRevisionRevertResolveTheirsArgs;

/// Resolve a revert conflict by accepting the "theirs" version of each conflicting file.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads of the paths it resolves and of the side it takes, and once just before its
/// first write. Those reads find what it writes at and beside each path, and refuse where that
/// loses local work, with `LORE_ERROR_CODE_LOCAL_MODIFICATIONS`, or keeps a file of the instance's
/// repository twice, with `LORE_ERROR_CODE_NOT_SUPPORTED`. Where a direct read doesn't find the
/// current revision's copy of a conflicted file, as where the branches recorded the file under
/// different internal identifiers or the current revision lacks it, those reads also compare the
/// current revision with the side it takes, once, until they find each such copy, and to the end
/// where the current revision lacks one. For a path the view leaves out, where a direct read
/// doesn't settle whether the side it takes holds the current revision's file there elsewhere, they
/// also compare that side with the current revision, once, until they find each such file, and to
/// the end where that side lacks one. Where a direct read finds no copy in a side of a file it
/// keeps, they also walk the directories holding staged changes, once, for another copy of each
/// such file. Stopped there, it resolves nothing: the working tree and the staged changes stay as
/// they were. The reads in flight finish first, which bounds the time from the cancel to
/// `LORE_EVENT_COMPLETE`. From its first write to the end of the call it takes no cancel: it writes
/// the side it takes over each path, stages the files and directories, not links, that the view
/// leaves out below a directory it puts back, settles the links, marks resolved each directory
/// above the conflicts it settles that carries a conflict of its own and holds no conflict left,
/// and stores the staged changes, which the paths named, the directories it puts back, the links
/// and what is staged below each directory it marks bound. Events sent before the cancel are still
/// delivered. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revert Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVERT_RESOLVE_FILE` | `lore_revert_resolve_file_event_data_t` | Emitted for each directory with a conflict of its own that holds a conflict the resolve settles by keeping "theirs", once nothing below it is in conflict; not for the conflicts it settles, nor for a directory it settles whole, which held no conflict below it, or deletes as it empties it |
/// | `LORE_EVENT_REVERT_RESOLVE_REVISION` | `lore_revert_resolve_revision_event_data_t` | Emitted with the updated staged revision |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_revert_resolve_theirs(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionRevertResolveTheirsArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_revision_revert_resolve_theirs`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, for another call or process to let go of the instance or of one of its
/// stores, and for the connection to the remote to be established as it opens the instance. It also
/// stops in the reads of the paths it resolves and of the side it takes, and once just before its
/// first write. Those reads find what it writes at and beside each path, and refuse where that
/// loses local work, with `LORE_ERROR_CODE_LOCAL_MODIFICATIONS`, or keeps a file of the instance's
/// repository twice, with `LORE_ERROR_CODE_NOT_SUPPORTED`. Where a direct read doesn't find the
/// current revision's copy of a conflicted file, as where the branches recorded the file under
/// different internal identifiers or the current revision lacks it, those reads also compare the
/// current revision with the side it takes, once, until they find each such copy, and to the end
/// where the current revision lacks one. For a path the view leaves out, where a direct read
/// doesn't settle whether the side it takes holds the current revision's file there elsewhere, they
/// also compare that side with the current revision, once, until they find each such file, and to
/// the end where that side lacks one. Where a direct read finds no copy in a side of a file it
/// keeps, they also walk the directories holding staged changes, once, for another copy of each
/// such file. Stopped there, it resolves nothing: the working tree and the staged changes stay as
/// they were. The reads in flight finish first, which bounds the time from the cancel to
/// `LORE_EVENT_COMPLETE`. From its first write to the end of the call it takes no cancel: it writes
/// the side it takes over each path, stages the files and directories, not links, that the view
/// leaves out below a directory it puts back, settles the links, marks resolved each directory
/// above the conflicts it settles that carries a conflict of its own and holds no conflict left,
/// and stores the staged changes, which the paths named, the directories it puts back, the links
/// and what is staged below each directory it marks bound. Events sent before the cancel are still
/// delivered. On a virtual instance the call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Revert Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVERT_RESOLVE_FILE` | `lore_revert_resolve_file_event_data_t` | Emitted for each directory with a conflict of its own that holds a conflict the resolve settles by keeping "theirs", once nothing below it is in conflict; not for the conflicts it settles, nor for a directory it settles whole, which held no conflict below it, or deletes as it empties it |
/// | `LORE_EVENT_REVERT_RESOLVE_REVISION` | `lore_revert_resolve_revision_event_data_t` | Emitted with the updated staged revision |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_revert_resolve_theirs_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionRevertResolveTheirsArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreSharedStoreCreateArgs = crate::shared_store::LoreSharedStoreCreateArgs;

/// Create a new shared store at the specified path.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Shared Store Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_SHARED_STORE_CREATE` | `lore_shared_store_create_event_data_t` | Emitted on success after the shared store is created, carrying the path of the newly created store |
#[unsafe(no_mangle)]
pub extern "C" fn lore_shared_store_create(
    globals: &LoreGlobalArgs,
    args: &LoreSharedStoreCreateArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Create a new shared store at the specified path (async).
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Shared Store Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_SHARED_STORE_CREATE` | `lore_shared_store_create_event_data_t` | Emitted on success after the shared store is created, carrying the path of the newly created store |
#[unsafe(no_mangle)]
pub extern "C" fn lore_shared_store_create_async(
    globals: &LoreGlobalArgs,
    args: &LoreSharedStoreCreateArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreSharedStoreInfoArgs = crate::shared_store::LoreSharedStoreInfoArgs;

/// Retrieve the path of the configured default shared store.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Shared Store Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_SHARED_STORE_INFO` | `lore_shared_store_info_event_data_t` | Emitted on success carrying the path of the configured default shared store |
#[unsafe(no_mangle)]
pub extern "C" fn lore_shared_store_info(
    globals: &LoreGlobalArgs,
    args: &LoreSharedStoreInfoArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Retrieve the path of the configured default shared store (async).
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Shared Store Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_SHARED_STORE_INFO` | `lore_shared_store_info_event_data_t` | Emitted on success carrying the path of the configured default shared store |
#[unsafe(no_mangle)]
pub extern "C" fn lore_shared_store_info_async(
    globals: &LoreGlobalArgs,
    args: &LoreSharedStoreInfoArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreSharedStoreListArgs = crate::shared_store::LoreSharedStoreListArgs;

/// List every registered shared store.
///
/// This call does not take a cancel yet.
///
/// With `include_instances` set, each store's `instance_vfs_types` lists the VFS serving each
/// instance, and `instance_mount_states` lists its mount state. Both follow the order of
/// `instance_ids`. Each takes the same set of values, with the same meanings, as the `vfs_type` and
/// `mount_state` fields of a `LORE_EVENT_REPOSITORY_INSTANCE` event, respectively. The mount state
/// comes from the records of the process that runs this call, which can differ from the process
/// that runs `lore_repository_instance_list`.
///
/// For each instance whose VFS the call cannot read, a `LORE_EVENT_LOG` warning explains why.
/// If a reason applies to the whole external root, one warning for that reason reports the
/// number of affected instances instead. These warnings precede the `LORE_EVENT_SHARED_STORE_LIST`
/// event. The call still sends the warnings if it fails after reading those instances. If the
/// call runs in the caller's process, the callback receives these warnings only if that process
/// has called `lore_log_configure`.
///
/// With `include_instances` set, the call also checks the path of each instance it reads as
/// ordinary. This check has no time limit. The call cannot finish while any such path's file
/// system does not respond.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Shared Store Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_SHARED_STORE_LIST` | `lore_shared_store_list_event_data_t` | Emitted on success carrying every registered shared store, and the instances using each when `include_instances` is set, leaving out an instance registration the store can't read, which a `LORE_EVENT_LOG` warning counts. A store another process still holds once the listing has waited 3 seconds in all is carried without its instances, and a `LORE_EVENT_LOG` warning names it. With `include_instances` set and a service running in another process, the listing runs in the service, so this includes a store the calling process holds |
#[unsafe(no_mangle)]
pub extern "C" fn lore_shared_store_list(
    globals: &LoreGlobalArgs,
    args: &LoreSharedStoreListArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// List every registered shared store (async). It reports the VFS and the mount state of each
/// instance, sends the warnings and examines paths as `lore_shared_store_list` does.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Shared Store Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_SHARED_STORE_LIST` | `lore_shared_store_list_event_data_t` | Emitted on success carrying every registered shared store, and the instances using each when `include_instances` is set, leaving out an instance registration the store can't read, which a `LORE_EVENT_LOG` warning counts. A store another process still holds once the listing has waited 3 seconds in all is carried without its instances, and a `LORE_EVENT_LOG` warning names it. With `include_instances` set and a service running in another process, the listing runs in the service, so this includes a store the calling process holds |
#[unsafe(no_mangle)]
pub extern "C" fn lore_shared_store_list_async(
    globals: &LoreGlobalArgs,
    args: &LoreSharedStoreListArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreSharedStoreSetUseAutomaticallyArgs =
    crate::shared_store::LoreSharedStoreSetUseAutomaticallyArgs;

/// Set whether to automatically use the shared store.
///
/// This call does not take a cancel.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_shared_store_set_use_automatically(
    globals: &LoreGlobalArgs,
    args: &LoreSharedStoreSetUseAutomaticallyArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Set whether to automatically use the shared store (async).
///
/// This call does not take a cancel.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_shared_store_set_use_automatically_async(
    globals: &LoreGlobalArgs,
    args: &LoreSharedStoreSetUseAutomaticallyArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreStorageOpenArgs = crate::storage::open::LoreStorageOpenArgs;

/// Open a content-addressed storage handle.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED` and delivers no `LORE_EVENT_STORAGE_OPENED`: the call opens a handle
/// or none, never a handle half open. The call stops before it opens the stores of an instance, and
/// while it waits for another call or process to let go of one of them as it opens or claims them.
/// A stopped call keeps no claim on either store, and leaves the stores as an open that failed
/// there leaves them. A stop before the immutable store opens leaves the upgrade of an immutable
/// store an earlier release created to the next open. Once that upgrade starts, it runs to its end,
/// and its length follows the entries the store holds. That upgrade and the read of a store in
/// flight bound the time from the cancel to `LORE_EVENT_COMPLETE`. Once the call has claimed both
/// stores, and for a handle on stores in memory once it starts, the call runs to its end. A call
/// relayed to the service process runs to its end once relayed.
///
/// A disk-backed handle claims its stores for this process until it is released, so
/// another process using the same stores waits until then. The claim ends once
/// `lore_storage_close`, and `lore_revision_tree_close` of every revision tree
/// loaded against the handle, have completed.
///
/// # Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_STORAGE_OPENED` | `lore_storage_opened_event_data_t` | Emitted on success carrying the opened handle id |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status` is `0` on success or the error code on failure |
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_open(
    globals: &LoreGlobalArgs,
    args: &LoreStorageOpenArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Open a content-addressed storage handle (async variant).
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED` and delivers no `LORE_EVENT_STORAGE_OPENED`: the call opens a handle
/// or none, never a handle half open. The call stops before it opens the stores of an instance, and
/// while it waits for another call or process to let go of one of them as it opens or claims them.
/// A stopped call keeps no claim on either store, and leaves the stores as an open that failed
/// there leaves them. A stop before the immutable store opens leaves the upgrade of an immutable
/// store an earlier release created to the next open. Once that upgrade starts, it runs to its end,
/// and its length follows the entries the store holds. That upgrade and the read of a store in
/// flight bound the time from the cancel to `LORE_EVENT_COMPLETE`. Once the call has claimed both
/// stores, and for a handle on stores in memory once it starts, the call runs to its end. A call
/// relayed to the service process runs to its end once relayed.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_open_async(
    globals: &LoreGlobalArgs,
    args: &LoreStorageOpenArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreStoragePutItem = crate::storage::put::LoreStoragePutItem;
pub type LoreStoragePutArgs = crate::storage::put::LoreStoragePutArgs;

/// Store one or more content-addressed buffers.
///
/// A cancel stops the call before the next item it would start. The call then starts no more items,
/// waits for the items it started, which run to their end and report their own results, reports
/// each item it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_STORAGE_PUT_ITEM_COMPLETE`, and completes with `LORE_ERROR_CODE_CANCELLED`. A call
/// that had started every item reports its own status. The items in flight bound the time from the
/// cancel to `LORE_EVENT_COMPLETE`. The stores are as after the same call made with only the items
/// it started. `LORE_EVENT_STORAGE_PUT_STATS` counts each item it did not start as failed.
///
/// # Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_STORAGE_PUT_ITEM_COMPLETE` | `lore_storage_put_item_complete_event_data_t` | Emitted once per input item — success or failure; `stored_local`/`stored_remote` report where the content landed |
/// | `LORE_EVENT_STORAGE_PUT_STATS` | `lore_storage_put_stats_event_data_t` | Emitted once at `stats >= 1`, after every item has finished and before `LORE_EVENT_COMPLETE`, whether or not items failed; not emitted for a call with no items or one that fails before its items run |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status` is `0` iff every item succeeded, else the error code |
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_put(
    globals: &LoreGlobalArgs,
    args: &LoreStoragePutArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Store one or more content-addressed buffers (async variant).
///
/// A cancel stops the call before the next item it would start. The call then starts no more items,
/// waits for the items it started, which run to their end and report their own results, reports
/// each item it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_STORAGE_PUT_ITEM_COMPLETE`, and completes with `LORE_ERROR_CODE_CANCELLED`. A call
/// that had started every item reports its own status. The items in flight bound the time from the
/// cancel to `LORE_EVENT_COMPLETE`. The stores are as after the same call made with only the items
/// it started. `LORE_EVENT_STORAGE_PUT_STATS` counts each item it did not start as failed.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_put_async(
    globals: &LoreGlobalArgs,
    args: &LoreStoragePutArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreStorageGetItem = crate::storage::get::LoreStorageGetItem;
pub type LoreStorageGetArgs = crate::storage::get::LoreStorageGetArgs;

/// Read one or more content-addressed buffers.
///
/// A cancel stops the call before the next item it would start. The call then starts no more items,
/// waits for the items it started, which run to their end and report their own results, reports
/// each item it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_STORAGE_GET_ITEM_COMPLETE`, and completes with `LORE_ERROR_CODE_CANCELLED`. A call
/// that had started every item reports its own status. The items in flight bound the time from the
/// cancel to `LORE_EVENT_COMPLETE`. The stores are as after the same call made with only the items
/// it started.
///
/// # Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_STORAGE_GET_HEADER` | `lore_storage_get_header_event_data_t` | Size of the item's reassembled content, emitted before any DATA events |
/// | `LORE_EVENT_STORAGE_GET_DATA` | `lore_storage_get_data_event_data_t` | Payload bytes — valid only during the callback invocation |
/// | `LORE_EVENT_STORAGE_GET_ITEM_COMPLETE` | `lore_storage_get_item_complete_event_data_t` | Terminal per-item event |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status` is `0` iff every item succeeded, else the error code |
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_get(
    globals: &LoreGlobalArgs,
    args: &LoreStorageGetArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Read one or more content-addressed buffers (async variant).
///
/// A cancel stops the call before the next item it would start. The call then starts no more items,
/// waits for the items it started, which run to their end and report their own results, reports
/// each item it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_STORAGE_GET_ITEM_COMPLETE`, and completes with `LORE_ERROR_CODE_CANCELLED`. A call
/// that had started every item reports its own status. The items in flight bound the time from the
/// cancel to `LORE_EVENT_COMPLETE`. The stores are as after the same call made with only the items
/// it started.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_get_async(
    globals: &LoreGlobalArgs,
    args: &LoreStorageGetArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreStorageGetResolvedItem = crate::storage::get_resolved::LoreStorageGetResolvedItem;
pub type LoreStorageGetResolvedArgs = crate::storage::get_resolved::LoreStorageGetResolvedArgs;

/// Resolve one or more mutable keys and read the content they name, in one round trip.
///
/// A cancel stops the call before the next item it would start. The call then starts no more items,
/// waits for the items it started, which run to their end and report their own results, reports
/// each item it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_STORAGE_GET_ITEM_COMPLETE`, and completes with `LORE_ERROR_CODE_CANCELLED`. A call
/// that had started every item reports its own status. The items in flight bound the time from the
/// cancel to `LORE_EVENT_COMPLETE`. The stores are as after the same call made with only the items
/// it started.
///
/// `lore_storage_mutable_load` followed by `lore_storage_get`, performed by the server. The keys
/// are read under the `LORE_KEY_TYPE_RESOLVE` key type, which is what `lore_storage_put_resolved`
/// publishes; no other key type is resolvable this way.
///
/// The `address` in every event is the *resolved* address, so a caller can learn the key-to-hash
/// mapping from the event stream. A key with no mapping, or one naming absent content, reports
/// `error_code = ADDRESS_NOT_FOUND`, and the terminal event then carries a zero address.
///
/// Set `streaming` to receive one `LORE_EVENT_STORAGE_GET_DATA` per leaf fragment instead of a
/// single reassembled buffer, exactly as `lore_storage_get` does. Without it the whole content is
/// materialised in memory before the first byte reaches the callback, so a key naming something
/// large should set it.
///
/// Set `fragments` to receive one `LORE_EVENT_STORAGE_GET_FRAGMENT` per leaf fragment in place of
/// `LORE_EVENT_STORAGE_GET_DATA`, each carrying the leaf's `lore_fragment_t` and its payload as
/// stored. No leaf is expanded or checked against its hash. A hole of the content arrives as a
/// `LORE_EVENT_STORAGE_GET_FRAGMENT` whose fragment has a `size_payload` of zero and no payload,
/// covering `size_content` bytes that read as zeros.
///
/// # Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_STORAGE_GET_HEADER` | `lore_storage_get_header_event_data_t` | Size of the item's reassembled content, emitted before any DATA events |
/// | `LORE_EVENT_STORAGE_GET_DATA` | `lore_storage_get_data_event_data_t` | Payload bytes — valid only during the callback invocation. One event per item, or one per leaf fragment when `streaming` is set |
/// | `LORE_EVENT_STORAGE_GET_FRAGMENT` | `lore_storage_get_fragment_event_data_t` | One leaf fragment and its payload, in content order, when `fragments` is set. The payload is valid only during the callback invocation |
/// | `LORE_EVENT_STORAGE_GET_ITEM_COMPLETE` | `lore_storage_get_item_complete_event_data_t` | Terminal per-item event |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status` is `0` iff every item succeeded, else the error code |
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_get_resolved(
    globals: &LoreGlobalArgs,
    args: &LoreStorageGetResolvedArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Resolve one or more mutable keys and read the content they name (async variant).
///
/// A cancel stops the call before the next item it would start. The call then starts no more items,
/// waits for the items it started, which run to their end and report their own results, reports
/// each item it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_STORAGE_GET_ITEM_COMPLETE`, and completes with `LORE_ERROR_CODE_CANCELLED`. A call
/// that had started every item reports its own status. The items in flight bound the time from the
/// cancel to `LORE_EVENT_COMPLETE`. The stores are as after the same call made with only the items
/// it started.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_get_resolved_async(
    globals: &LoreGlobalArgs,
    args: &LoreStorageGetResolvedArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreStoragePutResolvedItem = crate::storage::put_resolved::LoreStoragePutResolvedItem;
pub type LoreStoragePutResolvedArgs = crate::storage::put_resolved::LoreStoragePutResolvedArgs;

/// Store one or more buffers and publish a mutable key naming each, in one round trip.
///
/// A cancel stops the call before the next item it would start. The call then starts no more items,
/// waits for the items it started, which run to their end and report their own results, reports
/// each item it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_STORAGE_PUT_ITEM_COMPLETE`, and completes with `LORE_ERROR_CODE_CANCELLED`. A call
/// that had started every item reports its own status. The items in flight bound the time from the
/// cancel to `LORE_EVENT_COMPLETE`. The stores are as after the same call made with only the items
/// it started. `LORE_EVENT_STORAGE_PUT_STATS` counts each item it did not start as failed.
///
/// `lore_storage_put` followed by `lore_storage_mutable_store`, with the mapping riding on
/// whichever request carries the content's top-level fragment rather than costing one of its own.
/// The key is published under `LORE_KEY_TYPE_RESOLVE`, making it readable by
/// `lore_storage_get_resolved`, and the mapping is written only once the content is stored — so a
/// key published this way never resolves to content that is not there. Writing the same key type
/// directly with `lore_storage_mutable_store` carries no such guarantee. Content the server
/// already holds uploads nothing, so its key takes a mapping write instead — still one request.
///
/// The local store always receives both the content and the mapping. `remote_write = 1` also
/// publishes them remotely, matching `lore_storage_put`; there is no local-then-remote fallback.
/// A zero `key` or a zero `partition` rejects with `INVALID_ARGUMENTS`.
///
/// A zero-length `data` **removes** the key's mapping rather than publishing one: no content is
/// stored, the key is set to the zero hash, and `lore_storage_get_resolved` then reports
/// `ADDRESS_NOT_FOUND` for it. The terminal event carries the zero content hash and the caller's
/// context.
///
/// With `remote_write = 0` this evicts only the locally cached mapping. The local mutable store
/// is a cache, not an authority, so a key published remotely resolves again on the next call.
/// Deleting a published key requires `remote_write = 1`.
///
/// A remote content upload that fails still leaves a successful local write, so the key is not
/// published remotely and `stored_remote` is `0` while `error_code` stays `NONE`. Check
/// `stored_remote`, not `error_code`, to confirm the key is visible to other clients.
///
/// Publishing is last-writer-wins. Two callers publishing the same key concurrently both
/// succeed, and the key ends up naming whichever content was published second — the first
/// publisher is not told it was overwritten. Callers needing to detect a lost update should
/// store the content with `lore_storage_put` and publish with
/// `lore_storage_mutable_compare_and_swap`, which costs the second round trip this operation
/// exists to avoid.
///
/// # Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_STORAGE_PUT_ITEM_COMPLETE` | `lore_storage_put_item_complete_event_data_t` | Emitted once per input item; `address` is the content the key now resolves to, and `stored_local`/`stored_remote` report where it landed |
/// | `LORE_EVENT_STORAGE_PUT_STATS` | `lore_storage_put_stats_event_data_t` | Emitted once at `stats >= 1`, after every item has finished and before `LORE_EVENT_COMPLETE`, whether or not items failed; not emitted for a call with no items or one that fails before its items run |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status` is `0` iff every item succeeded, else the error code |
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_put_resolved(
    globals: &LoreGlobalArgs,
    args: &LoreStoragePutResolvedArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Store one or more buffers and publish a mutable key naming each (async variant).
///
/// A cancel stops the call before the next item it would start. The call then starts no more items,
/// waits for the items it started, which run to their end and report their own results, reports
/// each item it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_STORAGE_PUT_ITEM_COMPLETE`, and completes with `LORE_ERROR_CODE_CANCELLED`. A call
/// that had started every item reports its own status. The items in flight bound the time from the
/// cancel to `LORE_EVENT_COMPLETE`. The stores are as after the same call made with only the items
/// it started. `LORE_EVENT_STORAGE_PUT_STATS` counts each item it did not start as failed.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_put_resolved_async(
    globals: &LoreGlobalArgs,
    args: &LoreStoragePutResolvedArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreStorageCloseArgs = crate::storage::close::LoreStorageCloseArgs;

/// Release a content-addressed storage handle.
///
/// This call does not take a cancel.
///
/// Subsequent calls against the same handle return `InvalidArguments`.
/// Close waits for the calls in flight on the handle, then flushes its stores
/// as `globals.sync_data` and `globals.fast_flush` ask, once the eviction and
/// compaction passes in flight on the immutable store have given up and a
/// verification in flight has ended. `LORE_EVENT_COMPLETE` fires once the
/// flush has finished. A failed flush still releases the handle, and close
/// returns the flush's error; a caller that must be able to retry a failed
/// flush calls `lore_storage_flush` before close. With `skip_flush` set, close
/// releases the handle once the calls in flight have ended, without a flush:
/// what the handle, and the revision trees closed while it was open, wrote
/// that no flush has written is lost once nothing holds the stores. The
/// handle's claim on its stores ends as `lore_storage_open` describes. With
/// `LORE_STORE_RETAIN` set to `1` or `true`, a disk-backed handle's stores stay
/// in memory without the claim for the window `store_keep_alive_seconds`
/// gives, so a `lore_storage_open` of the same repository in that window
/// reuses them. Retained stores holding writes no flush has written, after a
/// failed flush or with `skip_flush`, keep the lock on their directory until
/// the window ends or a later flush in the process writes them.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_close(
    globals: &LoreGlobalArgs,
    args: &LoreStorageCloseArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Release a content-addressed storage handle (async variant).
///
/// This call does not take a cancel.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_close_async(
    globals: &LoreGlobalArgs,
    args: &LoreStorageCloseArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreStorageFlushArgs = crate::storage::flush::LoreStorageFlushArgs;

/// Flush pending writes through the handle's stores.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops before it flushes the immutable store, and between
/// that flush and the flush of the mutable store. A flush it started runs to its end first, which
/// bounds the time from the cancel to `LORE_EVENT_COMPLETE`. The writes it did not flush stay
/// pending, as before the call, for a later flush or the handle's close to write, and the stores
/// stay consistent and usable.
///
/// On disk-backed stores this writes as `globals.sync_data` and `globals.fast_flush` ask.
/// On in-memory stores the underlying flush is a no-op and the call still
/// completes with `status: 0`.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_flush(
    globals: &LoreGlobalArgs,
    args: &LoreStorageFlushArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Flush pending writes through the handle's stores (async variant).
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops before it flushes the immutable store, and between
/// that flush and the flush of the mutable store. A flush it started runs to its end first, which
/// bounds the time from the cancel to `LORE_EVENT_COMPLETE`. The writes it did not flush stay
/// pending, as before the call, for a later flush or the handle's close to write, and the stores
/// stay consistent and usable.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_flush_async(
    globals: &LoreGlobalArgs,
    args: &LoreStorageFlushArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreStorageGetMetadataItem = crate::storage::get_metadata::LoreStorageGetMetadataItem;
pub type LoreStorageGetMetadataArgs = crate::storage::get_metadata::LoreStorageGetMetadataArgs;

/// Fetch fragment metadata for one or more `(partition, address)` pairs without paying the
/// payload bytes. Each item's terminal event carries the resolved `Fragment` (`flags`,
/// `size_payload`, `size_content`); on miss `error_code == ADDRESS_NOT_FOUND`. An item the remote
/// answers is written to the handle's local store as an entry without its payload, marked stored
/// durable, so a put of the same content uploads nothing.
///
/// A cancel stops the call before the next item it would start. The call then starts no more items,
/// waits for the items it started, which run to their end and report their own results, reports
/// each item it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_STORAGE_GET_METADATA_ITEM_COMPLETE`, and completes with `LORE_ERROR_CODE_CANCELLED`.
/// A call that had started every item reports its own status. The items in flight bound the time
/// from the cancel to `LORE_EVENT_COMPLETE`. The stores are as after the same call made with only
/// the items it started.
///
/// # Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_STORAGE_GET_METADATA_ITEM_COMPLETE` | `lore_storage_get_metadata_item_complete_event_data_t` | Per-item terminal event |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status` is `0` iff every item succeeded, else the error code |
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_get_metadata(
    globals: &LoreGlobalArgs,
    args: &LoreStorageGetMetadataArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Fetch fragment metadata for one or more addresses (async variant).
///
/// A cancel stops the call before the next item it would start. The call then starts no more items,
/// waits for the items it started, which run to their end and report their own results, reports
/// each item it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_STORAGE_GET_METADATA_ITEM_COMPLETE`, and completes with `LORE_ERROR_CODE_CANCELLED`.
/// A call that had started every item reports its own status. The items in flight bound the time
/// from the cancel to `LORE_EVENT_COMPLETE`. The stores are as after the same call made with only
/// the items it started.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_get_metadata_async(
    globals: &LoreGlobalArgs,
    args: &LoreStorageGetMetadataArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreStorageObliterateArgs = crate::storage::obliterate::LoreStorageObliterateArgs;

/// Delete one or more `(partition, address)` entries from the store.
///
/// A cancel stops the call before the next item it would start, and stops an item that waits to
/// send its request to the remote again after the remote asked it to slow down. The call then
/// starts no more items and waits for the items it started. Each item it started runs its local
/// side to its end, as without a cancel, and reports it in `local_success` and `local_skipped`. An
/// item stopped in that wait reports `LORE_ERROR_CODE_CANCELLED` and `remote_success` 0 on its
/// `LORE_EVENT_STORAGE_OBLITERATE_ITEM_COMPLETE`, and leaves the address on the remote as the
/// remote held it, unless the item sent its request again after the connection to the remote was
/// lost, where the remote may have applied the request it sent first. Each item the call did not
/// start reports `LORE_ERROR_CODE_CANCELLED` and did nothing. Every other item runs to its end and
/// reports its own result. The call completes with `LORE_ERROR_CODE_CANCELLED`, or with its own
/// status where it ran every item to its end. A reconnect to the remote runs to its end. The items
/// in flight, with their requests to the remote and the reconnects under way, bound the time from
/// the cancel to `LORE_EVENT_COMPLETE`.
///
/// Idempotent on absent items; emits one `OBLITERATE_ITEM_COMPLETE` event
/// per item carrying `local_success` / `remote_success` / `error_code`.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_obliterate(
    globals: &LoreGlobalArgs,
    args: &LoreStorageObliterateArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Delete content (async variant).
///
/// A cancel stops the call before the next item it would start, and stops an item that waits to
/// send its request to the remote again after the remote asked it to slow down. The call then
/// starts no more items and waits for the items it started. Each item it started runs its local
/// side to its end, as without a cancel, and reports it in `local_success` and `local_skipped`. An
/// item stopped in that wait reports `LORE_ERROR_CODE_CANCELLED` and `remote_success` 0 on its
/// `LORE_EVENT_STORAGE_OBLITERATE_ITEM_COMPLETE`, and leaves the address on the remote as the
/// remote held it, unless the item sent its request again after the connection to the remote was
/// lost, where the remote may have applied the request it sent first. Each item the call did not
/// start reports `LORE_ERROR_CODE_CANCELLED` and did nothing. Every other item runs to its end and
/// reports its own result. The call completes with `LORE_ERROR_CODE_CANCELLED`, or with its own
/// status where it ran every item to its end. A reconnect to the remote runs to its end. The items
/// in flight, with their requests to the remote and the reconnects under way, bound the time from
/// the cancel to `LORE_EVENT_COMPLETE`.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_obliterate_async(
    globals: &LoreGlobalArgs,
    args: &LoreStorageObliterateArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreStorageMutableLoadItem = crate::storage::mutable_load::LoreStorageMutableLoadItem;
pub type LoreStorageMutableLoadArgs = crate::storage::mutable_load::LoreStorageMutableLoadArgs;

/// Read one or more mutable key values.
///
/// A cancel stops the call before the next item it would start. The call then starts no more items,
/// waits for the items it started, which run to their end and report their own results, reports
/// each item it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_STORAGE_MUTABLE_LOAD_ITEM_COMPLETE`, and completes with `LORE_ERROR_CODE_CANCELLED`.
/// A call that had started every item reports its own status. The items in flight bound the time
/// from the cancel to `LORE_EVENT_COMPLETE`. The stores are as after the same call made with only
/// the items it started.
///
/// Each item acts on the local mutable store by default, or the remote mutable store when
/// `globals.remote` is set (or the handle was opened remote-bound), over the shared storage
/// session.
///
/// # Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_STORAGE_MUTABLE_LOAD_ITEM_COMPLETE` | `lore_storage_mutable_load_item_complete_event_data_t` | Per-item terminal event carrying the value; `error_code == ADDRESS_NOT_FOUND` on a miss |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status: 0` iff every item succeeded |
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_mutable_load(
    globals: &LoreGlobalArgs,
    args: &LoreStorageMutableLoadArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Read one or more mutable key values (async variant).
///
/// A cancel stops the call before the next item it would start. The call then starts no more items,
/// waits for the items it started, which run to their end and report their own results, reports
/// each item it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_STORAGE_MUTABLE_LOAD_ITEM_COMPLETE`, and completes with `LORE_ERROR_CODE_CANCELLED`.
/// A call that had started every item reports its own status. The items in flight bound the time
/// from the cancel to `LORE_EVENT_COMPLETE`. The stores are as after the same call made with only
/// the items it started.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_mutable_load_async(
    globals: &LoreGlobalArgs,
    args: &LoreStorageMutableLoadArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreStorageMutableStoreItem = crate::storage::mutable_store::LoreStorageMutableStoreItem;
pub type LoreStorageMutableStoreArgs = crate::storage::mutable_store::LoreStorageMutableStoreArgs;

/// Write one or more mutable key-value pairs. Storing the null value removes the key.
///
/// A cancel stops the call before the next item it would start. The call then starts no more items,
/// waits for the items it started, which run to their end and report their own results, reports
/// each item it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_STORAGE_MUTABLE_STORE_ITEM_COMPLETE`, and completes with
/// `LORE_ERROR_CODE_CANCELLED`. A call that had started every item reports its own status. The
/// items in flight bound the time from the cancel to `LORE_EVENT_COMPLETE`. The stores are as after
/// the same call made with only the items it started.
///
/// Each item acts on the local mutable store by default, or the remote mutable store when
/// `globals.remote` is set (or the handle was opened remote-bound), over the shared storage
/// session.
///
/// # Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_STORAGE_MUTABLE_STORE_ITEM_COMPLETE` | `lore_storage_mutable_store_item_complete_event_data_t` | Per-item terminal event |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status: 0` iff every item succeeded |
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_mutable_store(
    globals: &LoreGlobalArgs,
    args: &LoreStorageMutableStoreArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Write one or more mutable key-value pairs (async variant).
///
/// A cancel stops the call before the next item it would start. The call then starts no more items,
/// waits for the items it started, which run to their end and report their own results, reports
/// each item it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_STORAGE_MUTABLE_STORE_ITEM_COMPLETE`, and completes with
/// `LORE_ERROR_CODE_CANCELLED`. A call that had started every item reports its own status. The
/// items in flight bound the time from the cancel to `LORE_EVENT_COMPLETE`. The stores are as after
/// the same call made with only the items it started.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_mutable_store_async(
    globals: &LoreGlobalArgs,
    args: &LoreStorageMutableStoreArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreStorageMutableCompareAndSwapItem =
    crate::storage::mutable_compare_and_swap::LoreStorageMutableCompareAndSwapItem;
pub type LoreStorageMutableCompareAndSwapArgs =
    crate::storage::mutable_compare_and_swap::LoreStorageMutableCompareAndSwapArgs;

/// Conditionally swap one or more mutable key values. Each item updates the key to `value` when
/// its current value matches `expected`, and reports the value the key held before the swap.
///
/// A cancel stops the call before the next item it would start. The call then starts no more items,
/// waits for the items it started, which run to their end and report their own results, reports
/// each item it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_STORAGE_MUTABLE_COMPARE_AND_SWAP_ITEM_COMPLETE`, and completes with
/// `LORE_ERROR_CODE_CANCELLED`. A call that had started every item reports its own status. The
/// items in flight bound the time from the cancel to `LORE_EVENT_COMPLETE`. The stores are as after
/// the same call made with only the items it started.
///
/// Each item acts on the local mutable store by default, or the remote mutable store when
/// `globals.remote` is set (or the handle was opened remote-bound), over the shared storage
/// session.
///
/// # Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_STORAGE_MUTABLE_COMPARE_AND_SWAP_ITEM_COMPLETE` | `lore_storage_mutable_compare_and_swap_item_complete_event_data_t` | Per-item terminal event carrying `previous`; the swap took effect when `previous == expected` |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status: 0` iff every item succeeded |
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_mutable_compare_and_swap(
    globals: &LoreGlobalArgs,
    args: &LoreStorageMutableCompareAndSwapArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Conditionally swap one or more mutable key values (async variant).
///
/// A cancel stops the call before the next item it would start. The call then starts no more items,
/// waits for the items it started, which run to their end and report their own results, reports
/// each item it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_STORAGE_MUTABLE_COMPARE_AND_SWAP_ITEM_COMPLETE`, and completes with
/// `LORE_ERROR_CODE_CANCELLED`. A call that had started every item reports its own status. The
/// items in flight bound the time from the cancel to `LORE_EVENT_COMPLETE`. The stores are as after
/// the same call made with only the items it started.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_mutable_compare_and_swap_async(
    globals: &LoreGlobalArgs,
    args: &LoreStorageMutableCompareAndSwapArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreStorageMutableListItem = crate::storage::mutable_list::LoreStorageMutableListItem;
pub type LoreStorageMutableListArgs = crate::storage::mutable_list::LoreStorageMutableListArgs;

/// List the mutable key-value pairs of a given type for one or more partitions.
///
/// A cancel stops the call before the next item it would start. The call then starts no more items,
/// waits for the items it started, which run to their end and report their own results, reports
/// each item it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_STORAGE_MUTABLE_LIST_ITEM_COMPLETE`, and completes with `LORE_ERROR_CODE_CANCELLED`.
/// A call that had started every item reports its own status. The items in flight bound the time
/// from the cancel to `LORE_EVENT_COMPLETE`. The stores are as after the same call made with only
/// the items it started.
///
/// Acts on the local mutable store only; a remote-targeted call (`globals.remote`, or a
/// remote-bound handle) is rejected with `INVALID_ARGUMENTS`. A zero/default partition lists
/// every partition the caller can access.
///
/// # Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_STORAGE_MUTABLE_LIST_ENTRY` | `lore_storage_mutable_list_entry_event_data_t` | One `(key, value)` pair, emitted before the item's terminal event |
/// | `LORE_EVENT_STORAGE_MUTABLE_LIST_ITEM_COMPLETE` | `lore_storage_mutable_list_item_complete_event_data_t` | Per-item terminal event |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status: 0` iff every item succeeded |
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_mutable_list(
    globals: &LoreGlobalArgs,
    args: &LoreStorageMutableListArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// List mutable key-value pairs (async variant).
///
/// A cancel stops the call before the next item it would start. The call then starts no more items,
/// waits for the items it started, which run to their end and report their own results, reports
/// each item it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_STORAGE_MUTABLE_LIST_ITEM_COMPLETE`, and completes with `LORE_ERROR_CODE_CANCELLED`.
/// A call that had started every item reports its own status. The items in flight bound the time
/// from the cancel to `LORE_EVENT_COMPLETE`. The stores are as after the same call made with only
/// the items it started.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_mutable_list_async(
    globals: &LoreGlobalArgs,
    args: &LoreStorageMutableListArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreStorageCopyArgs = crate::storage::copy::LoreStorageCopyArgs;

/// Copy content from one partition to another within the same store.
///
/// A cancel stops the call before the next item it would start. The call then starts no more items,
/// waits for the items it started, which run to their end and report their own results, reports
/// each item it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_STORAGE_COPY_ITEM_COMPLETE`, and completes with `LORE_ERROR_CODE_CANCELLED`. A call
/// that had started every item reports its own status. The items in flight bound the time from the
/// cancel to `LORE_EVENT_COMPLETE`. The stores are as after the same call made with only the items
/// it started. It also stops before it has the remote authorize the next source partition, and then
/// starts no item.
///
/// Same-partition source/target rejects with `INVALID_ARGUMENTS`. The
/// item's content hash is preserved; only the source address is carried
/// in the per-item event.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_copy(
    globals: &LoreGlobalArgs,
    args: &LoreStorageCopyArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Copy content (async variant).
///
/// A cancel stops the call before the next item it would start. The call then starts no more items,
/// waits for the items it started, which run to their end and report their own results, reports
/// each item it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_STORAGE_COPY_ITEM_COMPLETE`, and completes with `LORE_ERROR_CODE_CANCELLED`. A call
/// that had started every item reports its own status. The items in flight bound the time from the
/// cancel to `LORE_EVENT_COMPLETE`. The stores are as after the same call made with only the items
/// it started. It also stops before it has the remote authorize the next source partition, and then
/// starts no item.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_copy_async(
    globals: &LoreGlobalArgs,
    args: &LoreStorageCopyArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreStoragePutFileArgs = crate::storage::put_file::LoreStoragePutFileArgs;

/// Read one or more files into the content-addressed store.
///
/// A cancel stops the call before the next item it would start, and an item whose file is larger
/// than one fragment before the next fragment it would store. The call then starts no more items
/// or fragments, waits for those in flight, reports each item it stopped with
/// `LORE_ERROR_CODE_CANCELLED` on its `LORE_EVENT_STORAGE_PUT_ITEM_COMPLETE`, and completes with
/// `LORE_ERROR_CODE_CANCELLED`. A call that stopped no item reports its own status. The items and
/// fragments in flight bound the time from the cancel to `LORE_EVENT_COMPLETE`. An item stopped
/// between fragments keeps the fragments it stored, whole, and stores no list naming them and no
/// address. The stores are otherwise as after the same call made with only the items it did not
/// stop. `LORE_EVENT_STORAGE_PUT_STATS` counts each item it stopped as failed.
///
/// Empty files short-circuit to the zero-hash address without opening for read.
///
/// # Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_STORAGE_PUT_ITEM_COMPLETE` | `lore_storage_put_item_complete_event_data_t` | Emitted once per input item, carrying the computed address; `stored_local`/`stored_remote` report where the content landed |
/// | `LORE_EVENT_STORAGE_PUT_STATS` | `lore_storage_put_stats_event_data_t` | Emitted once at `stats >= 1`, after every item has finished and before `LORE_EVENT_COMPLETE`, whether or not items failed; not emitted for a call with no items or one that fails before its items run |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status` is `0` iff every item succeeded, else the error code |
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_put_file(
    globals: &LoreGlobalArgs,
    args: &LoreStoragePutFileArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Read files into the store (async variant).
///
/// A cancel stops the call before the next item it would start, and an item whose file is larger
/// than one fragment before the next fragment it would store. The call then starts no more items
/// or fragments, waits for those in flight, reports each item it stopped with
/// `LORE_ERROR_CODE_CANCELLED` on its `LORE_EVENT_STORAGE_PUT_ITEM_COMPLETE`, and completes with
/// `LORE_ERROR_CODE_CANCELLED`. A call that stopped no item reports its own status. The items and
/// fragments in flight bound the time from the cancel to `LORE_EVENT_COMPLETE`. An item stopped
/// between fragments keeps the fragments it stored, whole, and stores no list naming them and no
/// address. The stores are otherwise as after the same call made with only the items it did not
/// stop. `LORE_EVENT_STORAGE_PUT_STATS` counts each item it stopped as failed.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_put_file_async(
    globals: &LoreGlobalArgs,
    args: &LoreStoragePutFileArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreStorageGetFileArgs = crate::storage::get_file::LoreStorageGetFileArgs;

/// Write content-addressed payloads to filesystem paths.
///
/// A cancel stops the call before the next item it would start, and a multi-fragment write before
/// the next fragment it would fetch. The call then starts no more items or fetches, waits for the
/// items, fetches and writes in flight, reports each item it stopped with
/// `LORE_ERROR_CODE_CANCELLED` on its `LORE_EVENT_STORAGE_GET_ITEM_COMPLETE`, and completes with
/// `LORE_ERROR_CODE_CANCELLED`. A call that stopped no item reports its own status. The items,
/// fetches and writes in flight bound the time from the cancel to `LORE_EVENT_COMPLETE`. The
/// `path` of an item it stopped is left as it was. A stopped multi-fragment write removes
/// `<path>.loretmp`, except that a write of a range of at least 32 MiB keeps it and its resume
/// record, as a write that fails does. The kept `<path>.loretmp` holds what earlier writes left in
/// it and what the write wrote before the stop, or, where the write found that it cannot be
/// resumed, only what the write wrote after emptying it. The stores hold at most what the same call
/// made with only the items it started leaves in them.
///
/// Each item emits `LORE_EVENT_STORAGE_GET_ITEM_COMPLETE`. No HEADER or DATA events are produced —
/// the payload is written straight to disk. A multi-fragment write goes through `<path>.loretmp`,
/// the name of `path` with `.loretmp` appended, and renames it into place atomically, so the target
/// is either the finished range or untouched. The temporary file is emptied before anything is
/// written to it, so nothing a `<path>.loretmp` left by an earlier get held stays in it, except
/// where the write resumes from it, below. A hole the content was stored with (`skip_holes` on
/// `lore_storage_put_file`), a range holding no data, is left unwritten, so it is a hole of the
/// written file where its file system supports holes. On Windows a multi-fragment write makes its
/// file sparse before it sizes it, so a hole holds no storage there either. Every range of data is
/// written, zeros included: written zeros are data. On macOS, APFS allocates a hole of under 16 MiB beside data
/// as zeros when it writes that data out, so where the file system holds holes, once every range
/// of data is written the call writes the data out and deallocates the whole blocks of each hole
/// (`F_PUNCHHOLE`), and never a range of data. Where one cannot be deallocated, the call fails.
///
/// A multi-fragment write of a range of at least 32 MiB that fails, or that a process stops, keeps
/// `<path>.loretmp`, which takes disk space up to the size of the range, and beside it its *resume
/// record*, the file `<path>.loretmp.rec`, which names the content hash and the range the temporary
/// file holds. The rename into place comes after the resume record is removed, so a rename that
/// fails keeps the temporary file alone. A later call writing the same content, `offset` and
/// `length` to the same path resumes from them. It takes the temporary file's map of data ranges
/// once, reads back each fragment whose whole range is data there, and checks it against its
/// address, and fetches every other fragment: those that fail, and those of zeros. A hole is not
/// written, and of it the call reads back only the parts of the file-system blocks it shares with
/// the fragments beside it that hold data. A block is the unit a write allocates: on NTFS, 16
/// clusters. Where a whole block of a hole holds data in the temporary file, as every hole holding
/// a whole block does on a file system that reports no holes, where a part read back holds bytes
/// other than zeros, where the temporary file cannot be mapped, or where a part of a hole cannot
/// be read back, the call empties the file and writes the range again. On macOS, where the file
/// system holds holes, as APFS does, a whole block of a hole holding data does not empty the file,
/// since the call deallocates the whole blocks of every hole of the range before the rename. The
/// read covers every fragment of the range, so on a slow disk a resume of a mostly written range
/// can take longer than fetching it again over a fast link.
/// Where the file system refuses advisory locks, as some network file systems do, a write of any
/// length writes as a shorter one does.
///
/// What each write does with the two files at its path:
/// - a multi-fragment write of at least 32 MiB of other content or another range empties the
///   temporary file before it writes its own, and any one removes both files once it completes;
/// - a shorter multi-fragment write keeps nothing when it fails, and otherwise writes the temporary
///   file and renames it into place, leaving the resume record;
/// - a single-fragment write, and an item of the zero hash, write `path` directly and leave both.
///
/// A `path` takes one get at a time. Items that name the same path, in one call or in concurrent
/// calls of this function or `lore_storage_get_file_resolved`, are not supported. Even so,
/// multi-fragment writes of at least 32 MiB to one path exclude each other: such a write waits for
/// another one writing the same temporary file, while a shorter write neither waits nor is waited
/// for. Delete both files to reclaim the space of a write that will not be retried.
///
/// An `offset` past the end of the content is rejected with `INVALID_ARGUMENTS` without opening the
/// target, so a destination that was already there survives.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_get_file(
    globals: &LoreGlobalArgs,
    args: &LoreStorageGetFileArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Write content to file (async variant).
///
/// A cancel stops the call before the next item it would start, and a multi-fragment write before
/// the next fragment it would fetch. The call then starts no more items or fetches, waits for the
/// items, fetches and writes in flight, reports each item it stopped with
/// `LORE_ERROR_CODE_CANCELLED` on its `LORE_EVENT_STORAGE_GET_ITEM_COMPLETE`, and completes with
/// `LORE_ERROR_CODE_CANCELLED`. A call that stopped no item reports its own status. The items,
/// fetches and writes in flight bound the time from the cancel to `LORE_EVENT_COMPLETE`. The
/// `path` of an item it stopped is left as it was. A stopped multi-fragment write removes
/// `<path>.loretmp`, except that a write of a range of at least 32 MiB keeps it and its resume
/// record, as a write that fails does. The kept `<path>.loretmp` holds what earlier writes left in
/// it and what the write wrote before the stop, or, where the write found that it cannot be
/// resumed, only what the write wrote after emptying it. The stores hold at most what the same call
/// made with only the items it started leaves in them.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_get_file_async(
    globals: &LoreGlobalArgs,
    args: &LoreStorageGetFileArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreStoragePutFileResolvedItem =
    crate::storage::put_file_resolved::LoreStoragePutFileResolvedItem;
pub type LoreStoragePutFileResolvedArgs =
    crate::storage::put_file_resolved::LoreStoragePutFileResolvedArgs;

/// Store one or more files and publish a mutable key naming each, in one round trip.
///
/// A cancel stops the call before the next item it would start, and an item whose file is larger
/// than one fragment before the next fragment it would store. The call then starts no more items
/// or fragments, waits for those in flight, reports each item it stopped with
/// `LORE_ERROR_CODE_CANCELLED` on its `LORE_EVENT_STORAGE_PUT_ITEM_COMPLETE`, and completes with
/// `LORE_ERROR_CODE_CANCELLED`. A call that stopped no item reports its own status. The items and
/// fragments in flight bound the time from the cancel to `LORE_EVENT_COMPLETE`. An item stopped
/// between fragments keeps the fragments it stored, whole, stores no list naming them, and leaves
/// its key with the mapping it had. The stores are otherwise as after the same call made with only
/// the items it did not stop. `LORE_EVENT_STORAGE_PUT_STATS` counts each item it stopped as failed.
///
/// `lore_storage_put_resolved` reading its content from a path instead of a buffer, and identical
/// to it in everything but the source: the key is published under `LORE_KEY_TYPE_RESOLVE`, the
/// mapping is written only once the content is stored, publishing is last-writer-wins, and
/// `remote_write = 1` publishes remotely as well as locally.
///
/// The caller never loads the file, and the library holds no more than one fragment of it: a file
/// at or below the fragment threshold is read once into the single fragment it becomes, a larger
/// one chunks straight off disk.
///
/// A zero `key` or a zero `partition` rejects with `INVALID_ARGUMENTS`, as does a missing,
/// unreadable, or non-file `path` — a path that cannot be read is never taken for a delete, so a
/// typo cannot retract a live key. A **zero-length** file does retract it, exactly as a
/// zero-length `data` does in `lore_storage_put_resolved`.
///
/// A remote content upload that fails still leaves a successful local write, so the key is not
/// published remotely and `stored_remote` is `0` while `error_code` stays `NONE`. Check
/// `stored_remote`, not `error_code`, to confirm the key is visible to other clients.
///
/// # Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_STORAGE_PUT_ITEM_COMPLETE` | `lore_storage_put_item_complete_event_data_t` | Emitted once per input item; `address` is the content the key now resolves to, and `stored_local`/`stored_remote` report where it landed |
/// | `LORE_EVENT_STORAGE_PUT_STATS` | `lore_storage_put_stats_event_data_t` | Emitted once at `stats >= 1`, after every item has finished and before `LORE_EVENT_COMPLETE`, whether or not items failed; not emitted for a call with no items or one that fails before its items run |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status` is `0` iff every item succeeded, else the error code |
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_put_file_resolved(
    globals: &LoreGlobalArgs,
    args: &LoreStoragePutFileResolvedArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Store one or more files and publish a mutable key naming each (async variant).
///
/// A cancel stops the call before the next item it would start, and an item whose file is larger
/// than one fragment before the next fragment it would store. The call then starts no more items
/// or fragments, waits for those in flight, reports each item it stopped with
/// `LORE_ERROR_CODE_CANCELLED` on its `LORE_EVENT_STORAGE_PUT_ITEM_COMPLETE`, and completes with
/// `LORE_ERROR_CODE_CANCELLED`. A call that stopped no item reports its own status. The items and
/// fragments in flight bound the time from the cancel to `LORE_EVENT_COMPLETE`. An item stopped
/// between fragments keeps the fragments it stored, whole, stores no list naming them, and leaves
/// its key with the mapping it had. The stores are otherwise as after the same call made with only
/// the items it did not stop. `LORE_EVENT_STORAGE_PUT_STATS` counts each item it stopped as failed.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_put_file_resolved_async(
    globals: &LoreGlobalArgs,
    args: &LoreStoragePutFileResolvedArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreStorageGetFileResolvedItem =
    crate::storage::get_file_resolved::LoreStorageGetFileResolvedItem;
pub type LoreStorageGetFileResolvedArgs =
    crate::storage::get_file_resolved::LoreStorageGetFileResolvedArgs;

/// Resolve one or more mutable keys and write the content they name to filesystem paths, in one
/// round trip.
///
/// A cancel stops the call before the next item it would start, and a multi-fragment write before
/// the next fragment it would fetch. The call then starts no more items or fetches, waits for the
/// items, fetches and writes in flight, reports each item it stopped with
/// `LORE_ERROR_CODE_CANCELLED` on its `LORE_EVENT_STORAGE_GET_ITEM_COMPLETE`, and completes with
/// `LORE_ERROR_CODE_CANCELLED`. A call that stopped no item reports its own status. The items,
/// fetches and writes in flight bound the time from the cancel to `LORE_EVENT_COMPLETE`. The
/// `path` of an item it stopped is left as it was. A stopped multi-fragment write removes
/// `<path>.loretmp`, except that a write of a range of at least 32 MiB keeps it and its resume
/// record, as a write that fails does. The kept `<path>.loretmp` holds what earlier writes left in
/// it and what the write wrote before the stop, or, where the write found that it cannot be
/// resumed, only what the write wrote after emptying it. The stores hold at most what the same call
/// made with only the items it started leaves in them.
///
/// `lore_storage_get_resolved` writing to a path instead of to the callback. Nothing is held whole
/// on either side of the boundary: the resolve and the read of the root fragment share one request,
/// and the content goes to disk fragment by fragment at its own offset, so a key naming something
/// large needs neither the `streaming` mode nor a buffer for it. No
/// `LORE_EVENT_STORAGE_GET_HEADER` or `LORE_EVENT_STORAGE_GET_DATA` is emitted, as with
/// `lore_storage_get_file`.
///
/// The terminal event's `address` is the *resolved* address, so a caller still learns the
/// key-to-hash mapping. A key with no mapping, or one naming absent content, reports
/// `error_code = ADDRESS_NOT_FOUND`, carries a zero address, and leaves `path` untouched — there is
/// no zero-hash truncation as in `lore_storage_get_file`, because a resolve that finds nothing is a
/// miss rather than an address for empty content.
///
/// `offset` and `length` select part of the content, multi-fragment writes go through
/// `<path>.loretmp` and an atomic rename, and holes are left unwritten, all as in
/// `lore_storage_get_file`: the file holds exactly the requested range from its own first byte, and
/// the target is either the finished range or untouched. A write of a range of at least 32 MiB that
/// fails or stops keeps `<path>.loretmp` and its resume record, and is resumed from them, as in
/// `lore_storage_get_file`, by a call whose key resolves to the same content and that asks for the
/// same range. The files are kept, emptied and removed, and writes of at least 32 MiB to one path
/// exclude each other, as there. A start past the end is rejected with `INVALID_ARGUMENTS` without
/// opening the target, so a destination that was already there survives.
///
/// A `path` takes one get at a time. Items that name the same path, in one call or in concurrent
/// calls of this function or `lore_storage_get_file`, are not supported.
///
/// # Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_STORAGE_GET_ITEM_COMPLETE` | `lore_storage_get_item_complete_event_data_t` | Terminal per-item event, carrying the resolved address |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status` is `0` iff every item succeeded, else the error code |
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_get_file_resolved(
    globals: &LoreGlobalArgs,
    args: &LoreStorageGetFileResolvedArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Resolve mutable keys and write the content they name to files (async variant).
///
/// A cancel stops the call before the next item it would start, and a multi-fragment write before
/// the next fragment it would fetch. The call then starts no more items or fetches, waits for the
/// items, fetches and writes in flight, reports each item it stopped with
/// `LORE_ERROR_CODE_CANCELLED` on its `LORE_EVENT_STORAGE_GET_ITEM_COMPLETE`, and completes with
/// `LORE_ERROR_CODE_CANCELLED`. A call that stopped no item reports its own status. The items,
/// fetches and writes in flight bound the time from the cancel to `LORE_EVENT_COMPLETE`. The
/// `path` of an item it stopped is left as it was. A stopped multi-fragment write removes
/// `<path>.loretmp`, except that a write of a range of at least 32 MiB keeps it and its resume
/// record, as a write that fails does. The kept `<path>.loretmp` holds what earlier writes left in
/// it and what the write wrote before the stop, or, where the write found that it cannot be
/// resumed, only what the write wrote after emptying it. The stores hold at most what the same call
/// made with only the items it started leaves in them.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_get_file_resolved_async(
    globals: &LoreGlobalArgs,
    args: &LoreStorageGetFileResolvedArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreStorageUploadArgs = crate::storage::upload::LoreStorageUploadArgs;

/// Push locally-stored, not-yet-durable content to the remote store.
///
/// A cancel stops the call before the next item it would start. The call then starts no more items,
/// waits for the items it started, which run to their end and report their own results, reports
/// each item it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_STORAGE_UPLOAD_ITEM_COMPLETE`, and completes with `LORE_ERROR_CODE_CANCELLED`. A
/// call that had started every item reports its own status. The items in flight bound the time from
/// the cancel to `LORE_EVENT_COMPLETE`. The stores are as after the same call made with only the
/// items it started. `LORE_EVENT_STORAGE_PUT_STATS` counts each item it did not start as failed.
///
/// Whole-call pre-dispatch fails when the handle has no remote, when `globals.offline=1`,
/// or when `globals.local=1`. Per-item: `partition == 0` → `INVALID_ARGUMENTS`; zero hash and
/// already-durable both succeed with `already_durable=1` and no remote call; missing local
/// payload → `ADDRESS_NOT_FOUND`. Otherwise the bytes are uploaded and the local entry is
/// updated with `PayloadStoredDurable` set; an upload the remote does not take → `INTERNAL`.
///
/// # Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_STORAGE_UPLOAD_ITEM_COMPLETE` | `lore_storage_upload_item_complete_event_data_t` | Emitted once per input item — success or failure; `already_durable` is `1` where no upload was needed |
/// | `LORE_EVENT_STORAGE_PUT_STATS` | `lore_storage_put_stats_event_data_t` | Emitted once at `stats >= 1`, after every item has finished and before `LORE_EVENT_COMPLETE`, whether or not items failed; not emitted for a call with no items or one that fails before its items run |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status` is `0` iff every item succeeded, else the error code |
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_upload(
    globals: &LoreGlobalArgs,
    args: &LoreStorageUploadArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Upload deferred content (async variant).
///
/// A cancel stops the call before the next item it would start. The call then starts no more items,
/// waits for the items it started, which run to their end and report their own results, reports
/// each item it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_STORAGE_UPLOAD_ITEM_COMPLETE`, and completes with `LORE_ERROR_CODE_CANCELLED`. A
/// call that had started every item reports its own status. The items in flight bound the time from
/// the cancel to `LORE_EVENT_COMPLETE`. The stores are as after the same call made with only the
/// items it started. `LORE_EVENT_STORAGE_PUT_STATS` counts each item it did not start as failed.
#[unsafe(no_mangle)]
pub extern "C" fn lore_storage_upload_async(
    globals: &LoreGlobalArgs,
    args: &LoreStorageUploadArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreServiceStartArgs = crate::service::LoreServiceStartArgs;

/// Start the Lore background service, unless one is already running.
///
/// This call does not take a cancel yet.
///
/// Connects to the running service, and starts one when nothing is listening,
/// then asks it for its status. Returns `0` once a service is reachable, whether
/// it was already running or was started by this call, and at once in a program
/// whose service has claimed the service socket, while it may still be starting.
/// Each log message the service buffered while no command was running arrives as
/// a `LORE_EVENT_LOG` event of its level, emptying the buffer. Fails with error
/// code 32 (service unavailable) while a move of the external directories holds
/// the service socket, as no service runs then.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_service_start(
    globals: &LoreGlobalArgs,
    args: &LoreServiceStartArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command_locally)
}

/// Asynchronous version of `lore_service_start`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_service_start_async(
    globals: &LoreGlobalArgs,
    args: &LoreServiceStartArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, invoke_locally);
}

pub type LoreServiceStopArgs = crate::service::LoreServiceStopArgs;

/// Stop the running Lore background service.
///
/// This call does not take a cancel.
///
/// Does not start a service in order to stop one. Returns `0` when no service
/// is running, since that is the state the call asks for. A mount the service
/// cannot release because something holds it refuses the stop with `MountsBusy`,
/// unless the global `force` argument is set, which detaches busy mounts lazily.
/// Fails with error code 32 (service unavailable) while a move of the external
/// directories holds the service socket, and where the service closes the
/// connection without answering, as a service of an earlier release or one that
/// is stopping does.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_service_stop(
    globals: &LoreGlobalArgs,
    args: &LoreServiceStopArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command_locally)
}

/// Asynchronous version of `lore_service_stop`.
///
/// This call does not take a cancel.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_service_stop_async(
    globals: &LoreGlobalArgs,
    args: &LoreServiceStopArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, invoke_locally);
}

pub type LoreServiceStatusArgs = crate::service::LoreServiceStatusArgs;

/// Report whether the Lore background service is running, and its metadata.
///
/// This call does not take a cancel yet.
///
/// Answers from inside the service when called there, and otherwise reaches the
/// one that is listening. Nothing listening is an answer rather than a failure:
/// the call returns `0` with `running` set to `0`, so a caller branches on the
/// event rather than on a connection error. While a move of the external
/// directories holds the service socket, no service runs: the call also returns
/// `0` with `running` set to `0`, and `external_root_state` is
/// `LORE_EXTERNAL_ROOT_STATE_INTERRUPTED`. The `external_root`,
/// `external_root_state` and `external_leftovers` fields describe the external
/// root of the caller's global data directory whether or not a service runs. Also
/// hands back the log messages the service buffered while no command was running,
/// emptying the buffer as it reads it.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Operation-Specific Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_SERVICE_STATUS` | `lore_service_status_event_data_t` | Service running state and metadata |
/// | `LORE_EVENT_SERVICE_MESSAGE` | `lore_service_message_event_data_t` | A log message the service buffered outside command execution |
#[unsafe(no_mangle)]
pub extern "C" fn lore_service_status(
    globals: &LoreGlobalArgs,
    args: &LoreServiceStatusArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_service_status`.
///
/// This call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Operation-Specific Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_SERVICE_STATUS` | `lore_service_status_event_data_t` | Service running state and metadata |
/// | `LORE_EVENT_SERVICE_MESSAGE` | `lore_service_message_event_data_t` | A log message the service buffered outside command execution |
#[unsafe(no_mangle)]
pub extern "C" fn lore_service_status_async(
    globals: &LoreGlobalArgs,
    args: &LoreServiceStatusArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreServiceSetExecutableArgs = crate::service::LoreServiceSetExecutableArgs;

/// Name the executable the Lore background service runs from, for this machine.
///
/// This call does not take a cancel.
///
/// Written to the user-level global config, so it holds for later commands and
/// for other clients that read it. An empty `executable` clears the setting.
/// Naming it decides which build serves the machine, rather than leaving that to
/// whichever client happens to start a service first.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_service_set_executable(
    globals: &LoreGlobalArgs,
    args: &LoreServiceSetExecutableArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command_locally)
}

/// Asynchronous version of `lore_service_set_executable`.
///
/// This call does not take a cancel.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_service_set_executable_async(
    globals: &LoreGlobalArgs,
    args: &LoreServiceSetExecutableArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, invoke_locally);
}

pub type LoreServiceSetExternalDirectoryArgs = crate::service::LoreServiceSetExternalDirectoryArgs;

/// Move every virtual instance's external directory to a new external root, `args->path`, and
/// name it in the setting, for the caller's global data directory.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops during its first checks, before it asks for the
/// service's status, or before it stops the service, with nothing changed; while it waits for a
/// shared store to recover an interrupted move, which stays recorded; while it waits for the shared
/// stores to read the registered instances, or once it has read them, with nothing of its own
/// changed; and during the steps before its final switch, a copy included, or while it waits for
/// the shared stores of that switch, after which it undoes the move, as a failed move does, and the
/// external root stays where it was. An adopt or an abandon stops while it waits for a shared store
/// and just before it writes anything, having written nothing of its own; from there it runs to its
/// end and the call reports its own status. The entry being copied, the step in flight, the undo of
/// what the move copied and starting the service again bound the time from the cancel to
/// `LORE_EVENT_COMPLETE`. From its final switch the move runs to its end and the call reports its
/// own status, except that where the switch fails, a cancel ends the wait for a shared store of the
/// recovery that follows, and the move stays recorded. Asking for the service's status, stopping
/// the service and starting it again take no cancel: where the call stopped a service that it can
/// start again, it starts that service again and waits for it to answer, whether or not a cancel
/// arrived. It can't start a service of another build again. The service it stopped may not be
/// running when the call completes.
///
/// Runs in the calling process, and is never relayed to the service. Stops the running service
/// and holds its socket until the move ends, then starts the service again unless it is of
/// another build. A relative `path` resolves against the caller's working directory, and an
/// empty one names the default location in the global data directory. With `adopt`, points the
/// setting at `path`, a root that holds this global data directory's marker, and moves nothing;
/// with `abandon`, gives up the unavailable current root for a new, empty one at `path`. Both
/// together fail with error code 3 (invalid arguments). With `globals->dry_run`, runs every
/// check that needs nothing stopped, reports what it would do in `LORE_EVENT_LOG` events, and
/// changes nothing. With `globals->force`, the stop detaches busy mounts lazily, and programs
/// with files open through them get errors; without it, a busy mount fails the call with error
/// code 51 (mounts busy). A service that runs inside another program or in the calling program,
/// and another move that holds the service's socket, fail the call with error code 51. The call
/// returns only once the move holds the lock of every shared store its final switch needs, and
/// a store the calling program holds fails it with error code 51.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_service_set_external_directory(
    globals: &LoreGlobalArgs,
    args: &LoreServiceSetExternalDirectoryArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command_locally)
}

/// Asynchronous version of `lore_service_set_external_directory`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops during its first checks, before it asks for the
/// service's status, or before it stops the service, with nothing changed; while it waits for a
/// shared store to recover an interrupted move, which stays recorded; while it waits for the shared
/// stores to read the registered instances, or once it has read them, with nothing of its own
/// changed; and during the steps before its final switch, a copy included, or while it waits for
/// the shared stores of that switch, after which it undoes the move, as a failed move does, and the
/// external root stays where it was. An adopt or an abandon stops while it waits for a shared store
/// and just before it writes anything, having written nothing of its own; from there it runs to its
/// end and the call reports its own status. The entry being copied, the step in flight, the undo of
/// what the move copied and starting the service again bound the time from the cancel to
/// `LORE_EVENT_COMPLETE`. From its final switch the move runs to its end and the call reports its
/// own status, except that where the switch fails, a cancel ends the wait for a shared store of the
/// recovery that follows, and the move stays recorded. Asking for the service's status, stopping
/// the service and starting it again take no cancel: where the call stopped a service that it can
/// start again, it starts that service again and waits for it to answer, whether or not a cancel
/// arrived. It can't start a service of another build again. The service it stopped may not be
/// running when the call completes.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_service_set_external_directory_async(
    globals: &LoreGlobalArgs,
    args: &LoreServiceSetExternalDirectoryArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, invoke_locally);
}

pub type LoreServiceSetUseAutomaticallyArgs = crate::service::LoreServiceSetUseAutomaticallyArgs;

/// Set whether commands are carried out by the Lore background service.
///
/// This call does not take a cancel.
///
/// Written to the user-level global config, so the service stays in use for
/// later commands rather than for one command at a time. A non-zero `enabled`
/// turns it on; zero turns it off.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_service_set_use_automatically(
    globals: &LoreGlobalArgs,
    args: &LoreServiceSetUseAutomaticallyArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command_locally)
}

/// Asynchronous version of `lore_service_set_use_automatically`.
///
/// This call does not take a cancel.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
#[unsafe(no_mangle)]
pub extern "C" fn lore_service_set_use_automatically_async(
    globals: &LoreGlobalArgs,
    args: &LoreServiceSetUseAutomaticallyArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, invoke_locally);
}

pub type LoreNotificationSubscribeArgs = crate::notification::LoreNotificationSubscribeArgs;

/// Subscribe to repository notifications.
///
/// `LORE_EVENT_COMPLETE` means the subscription is in place, and the callback and its
/// `user_context` stay in use until `LORE_EVENT_END`. Cancelling the call's token after
/// `COMPLETE` ends the subscription, as `lore_notification_unsubscribe` does, and `END` follows.
/// `lore_shutdown` ends it the same way. Where a subscription to the repository is already in
/// place, the call changes nothing, `END` follows `COMPLETE`, and its token does not end that
/// subscription. Until `COMPLETE`, this call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Notification Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_NOTIFICATION_SUBSCRIBED` | `lore_notification_subscribed_event_data_t` | Emitted when successfully subscribed to repository notifications |
/// | `LORE_EVENT_NOTIFICATION_BRANCH_CREATED` | `lore_notification_branch_created_event_data_t` | Emitted when a branch is created in the repository (push notification) |
/// | `LORE_EVENT_NOTIFICATION_BRANCH_DELETED` | `lore_notification_branch_deleted_event_data_t` | Emitted when a branch is deleted in the repository (push notification) |
/// | `LORE_EVENT_NOTIFICATION_BRANCH_PUSHED` | `lore_notification_branch_pushed_event_data_t` | Emitted when a branch is pushed to (push notification) |
/// | `LORE_EVENT_NOTIFICATION_RESOURCE_LOCKED` | `lore_notification_resource_locked_event_data_t` | Emitted when a resource is locked (push notification) |
/// | `LORE_EVENT_NOTIFICATION_RESOURCE_UNLOCKED` | `lore_notification_resource_unlocked_event_data_t` | Emitted when a resource is unlocked (push notification) |
/// | `LORE_EVENT_NOTIFICATION_REPOSITORY_RENAMED` | `lore_notification_repository_renamed_event_data_t` | Emitted when the repository is renamed (push notification) |
#[unsafe(no_mangle)]
pub extern "C" fn lore_notification_subscribe(
    globals: &LoreGlobalArgs,
    args: &LoreNotificationSubscribeArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_notification_subscribe`.
///
/// `LORE_EVENT_COMPLETE` means the subscription is in place, and the callback and its
/// `user_context` stay in use until `LORE_EVENT_END`. Cancelling the call's token after
/// `COMPLETE` ends the subscription, as `lore_notification_unsubscribe` does, and `END` follows.
/// `lore_shutdown` ends it the same way. Where a subscription to the repository is already in
/// place, the call changes nothing, `END` follows `COMPLETE`, and its token does not end that
/// subscription. Until `COMPLETE`, this call does not take a cancel yet.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Notification Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_NOTIFICATION_SUBSCRIBED` | `lore_notification_subscribed_event_data_t` | Emitted when successfully subscribed to repository notifications |
/// | `LORE_EVENT_NOTIFICATION_BRANCH_CREATED` | `lore_notification_branch_created_event_data_t` | Emitted when a branch is created in the repository (push notification) |
/// | `LORE_EVENT_NOTIFICATION_BRANCH_DELETED` | `lore_notification_branch_deleted_event_data_t` | Emitted when a branch is deleted in the repository (push notification) |
/// | `LORE_EVENT_NOTIFICATION_BRANCH_PUSHED` | `lore_notification_branch_pushed_event_data_t` | Emitted when a branch is pushed to (push notification) |
/// | `LORE_EVENT_NOTIFICATION_RESOURCE_LOCKED` | `lore_notification_resource_locked_event_data_t` | Emitted when a resource is locked (push notification) |
/// | `LORE_EVENT_NOTIFICATION_RESOURCE_UNLOCKED` | `lore_notification_resource_unlocked_event_data_t` | Emitted when a resource is unlocked (push notification) |
/// | `LORE_EVENT_NOTIFICATION_REPOSITORY_RENAMED` | `lore_notification_repository_renamed_event_data_t` | Emitted when the repository is renamed (push notification) |
#[unsafe(no_mangle)]
pub extern "C" fn lore_notification_subscribe_async(
    globals: &LoreGlobalArgs,
    args: &LoreNotificationSubscribeArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreNotificationUnsubscribeArgs = crate::notification::LoreNotificationUnsubscribeArgs;

/// Unsubscribe from repository notifications.
///
/// This call does not take a cancel.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Notification Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_NOTIFICATION_UNSUBSCRIBED` | `lore_notification_unsubscribed_event_data_t` | Emitted when successfully unsubscribed from repository notifications |
#[unsafe(no_mangle)]
pub extern "C" fn lore_notification_unsubscribe(
    globals: &LoreGlobalArgs,
    args: &LoreNotificationUnsubscribeArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_notification_unsubscribe`.
///
/// This call does not take a cancel.
///
/// # Events
///
/// Events are delivered via the callback as `lore_event_t`. Use the `tag` field to identify the event type.
///
/// ## Standard Events
///
/// These events are emitted by all interface functions:
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | Diagnostic messages throughout execution |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | Always emitted at the end; `status` is `0` on success or the error code on failure |
/// | `LORE_EVENT_END` | `lore_end_event_data_t` | Always emitted after `COMPLETE` to signal callback termination |
///
/// ## Notification Events
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_NOTIFICATION_UNSUBSCRIBED` | `lore_notification_unsubscribed_event_data_t` | Emitted when successfully unsubscribed from repository notifications |
#[unsafe(no_mangle)]
pub extern "C" fn lore_notification_unsubscribe_async(
    globals: &LoreGlobalArgs,
    args: &LoreNotificationUnsubscribeArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

/// Apply the given logging configuration.
///
/// Returns 0 when the configuration was applied and a non-zero value when it
/// was not.
#[unsafe(no_mangle)]
pub extern "C" fn lore_log_configure(config: &LoreLogConfig) -> i32 {
    log::configure(config)
}

/// Create a cancel token, to set in the `cancel_token` of the global arguments
/// of one or more calls and cancel them with `lore_cancel`. Destroy it with
/// `lore_cancel_token_destroy`.
///
/// Returns the token, or zero, which is never a token, once `lore_shutdown`
/// has ended the library or when no more tokens can be created.
#[unsafe(no_mangle)]
pub extern "C" fn lore_cancel_token_create() -> LoreCancelToken {
    crate::cancel::create()
}

/// Ask every call that carries `token` to stop. Returns at once, without
/// waiting for any call.
///
/// A call that starts with a cancelled token completes at once with
/// `LORE_ERROR_CODE_CANCELLED`, unless its reference says "This call does not
/// take a cancel.". A token stays cancelled. A call already running when it is
/// cancelled stops at a point where stopping is safe, then delivers
/// `LORE_EVENT_COMPLETE` and `LORE_EVENT_END` as every call does. A call whose
/// reference says "This call does not take a cancel yet." runs to its end and
/// reports its own status. A call relayed to the service process runs to its
/// end once relayed, and one whose token is cancelled before it starts still
/// completes at once with `LORE_ERROR_CODE_CANCELLED`.
///
/// Callable from any thread, more than once, and from inside an event
/// callback. Not safe to call from a signal handler. Does nothing for zero, for
/// a value that names no token, and once `lore_shutdown` has ended the library.
#[unsafe(no_mangle)]
pub extern "C" fn lore_cancel(token: LoreCancelToken) {
    crate::cancel::cancel(token);
}

/// Destroy `token`. Calls that carry it run on, and can no longer be cancelled
/// with it: cancel the token first for them to stop. Safe at any time and from
/// any thread. Does nothing for zero and for a value that names no token.
///
/// The library can hand out a destroyed handle again, so a caller must not
/// cancel or pass a token after destroying it.
#[unsafe(no_mangle)]
pub extern "C" fn lore_cancel_token_destroy(token: LoreCancelToken) {
    crate::cancel::destroy(token);
}

/// Shut the library down, stopping its worker threads and releasing the
/// resources it holds. Call this when no further calls will be made.
///
/// From the moment it starts, the library refuses every new call with
/// `LORE_ERROR_CODE_SHUT_DOWN`. Shutdown cancels every call still running,
/// whether or not it carries a cancel token, and ends every notification
/// subscription, then waits up to 10 seconds for every call, those on open
/// storage and revision tree handles included, to end. A call that does not
/// take a cancel, or does not take one yet, runs to its end meanwhile.
///
/// Returns:
///
/// - `0` once every call has ended. Revision tree handles still open are
///   closed, then storage handles still open. Closing them flushes, without a
///   sync of what the flush writes, the stores of each storage handle, and
///   those of each tree whose storage handle has closed. Shutdown waits for
///   these flushes, and logs one that fails. The library no longer uses any
///   memory or callback passed to it, and every cancel token is destroyed.
/// - `LORE_ERROR_CODE_CALLS_STILL_RUNNING` when a call was still running after
///   10 seconds. Nothing has ended: each call still running goes on using the
///   memory and the callback passed to it until it delivers
///   `LORE_EVENT_COMPLETE` and `LORE_EVENT_END`, and new calls are still
///   refused. Call `lore_shutdown` again to wait again.
/// - `LORE_ERROR_CODE_SHUT_DOWN_IN_CALLBACK` when called from inside an event
///   callback, where it would wait for the call it was called from. Nothing
///   changes.
/// - `LORE_ERROR_CODE_SHUT_DOWN` once the library has ended.
#[unsafe(no_mangle)]
pub extern "C" fn lore_shutdown() -> i32 {
    match crate::shutdown() {
        crate::ShutdownOutcome::Ended => 0,
        crate::ShutdownOutcome::CallsStillRunning => CallsStillRunning.ffi_code(),
        crate::ShutdownOutcome::InCallback => ShutDownInCallback.ffi_code(),
        crate::ShutdownOutcome::AlreadyEnded => ShutDown.ffi_code(),
    }
}

/// Limits the total number of threads Lore sizes its pools for.
///
/// Pass `0` for "no limit", which is the default and sizes every pool from the
/// host's processor count. The `LORE_MAX_THREADS` environment variable overrides
/// this count when set above zero.
///
/// # The pools
///
/// Four pools share the limit:
///
/// - **worker** — the async runtime executing Lore's own work. Asks for one
///   thread per processor.
/// - **blocking** — OS APIs with no async form (keyring, cloud SDK
///   initialization, service IPC). Asks for 3 regardless of processor count,
///   two for the async runtime and one for the network runtime, because file
///   I/O does not run here.
/// - **net** — the network runtime carrying QUIC, TLS and HTTP/2, kept separate
///   so protocol timers are not delayed by other work. Asks for 2 on a client,
///   one per processor on a server.
/// - **io** — the syscall pool every file operation dispatches through. Asks for
///   twice the processor count, capped at 16.
///
/// # How a limit is divided
///
/// Each pool states an ideal, as above. Where a pool takes a configuration or
/// environment control (`LORE_NET_THREADS`, `LORE_IO_POOL_THREADS`, the server's
/// thread settings), that control raises the pool's ideal — it never sets the
/// pool's final size, so no knob can lift the process above a limit set here.
/// Retired per-pool variables are ignored outright.
///
/// With no limit, every pool gets its ideal. With one, the blocking pool and the
/// net pool keep their ideals, and the worker pool and the io pool split the rest
/// evenly; on a server, whose net pool asks for one thread per processor, the net
/// pool shares the split too. No pool in the split gets more than its ideal: what
/// it leaves goes evenly to the others, and odd threads go to the worker pool
/// first, then the net pool, then the io pool. Where the split would leave a pool
/// fewer than 2, those pools keep 2 each and the pools outside the split are
/// scaled into the rest by the largest-remainder method: each is granted its
/// proportional share, and the threads left over by rounding go to the pools with
/// the largest remainders. A pool never drops below
/// 2 threads, since a starved pool can deadlock work another pool waits on. That
/// floor outranks the limit, so a limit below 8 yields 8.
///
/// # What is not counted
///
/// Threads the host application or a linked library creates. Lore accounts only
/// for its own threads, except one: unless an allocator was installed with
/// `lore_set_allocator` or `LORE_ALLOCATOR` selects the system allocator, Lore
/// runs a thread outside the limit, `lore-heap-reap`, which sleeps except while
/// it returns the memory of idle threads.
///
/// Must be called before the first Lore operation, while the runtime is still
/// unconstructed. Returns `0` if the limit was applied, `1` if it had already
/// been set (or the runtime was already running).
#[unsafe(no_mangle)]
pub extern "C" fn lore_set_thread_limit(count: usize) -> i32 {
    if crate::set_thread_limit(count) { 0 } else { 1 }
}

pub type LoreAllocFn = unsafe extern "C" fn(align: usize, size: usize) -> *mut std::ffi::c_void;
pub type LoreAllocZeroedFn =
    unsafe extern "C" fn(align: usize, size: usize) -> *mut std::ffi::c_void;
pub type LoreReallocFn = unsafe extern "C" fn(
    ptr: *mut std::ffi::c_void,
    align: usize,
    size: usize,
) -> *mut std::ffi::c_void;
pub type LoreDeallocFn = unsafe extern "C" fn(ptr: *mut std::ffi::c_void);

/// Install the memory allocator the library uses for its own allocations.
/// Provide functions for allocation, zeroed allocation, reallocation and
/// freeing. Call this before the library makes its first allocation; once it
/// has allocated, the allocator can no longer be changed.
///
/// Returns 0 when the allocator was installed and a non-zero value when it was
/// too late to install one, in which case the call does nothing.
#[unsafe(no_mangle)]
pub extern "C" fn lore_set_allocator(
    alloc: LoreAllocFn,
    alloc_zeroed: LoreAllocZeroedFn,
    realloc: LoreReallocFn,
    dealloc: LoreDeallocFn,
) -> i32 {
    if lore_base::allocator::set_external_allocator(lore_base::allocator::ExternalAllocator {
        alloc,
        alloc_zeroed,
        realloc,
        dealloc,
    }) {
        0
    } else {
        1
    }
}

/// Return the library version as a NUL-terminated string: `LORE_INTERFACE_VERSION`,
/// then `+` and the build name. The string is owned by the library and must not
/// be freed by the caller.
#[unsafe(no_mangle)]
pub extern "C" fn lore_version() -> *const std::ffi::c_char {
    lore_base::version::LORE_LIBRARY_VERSION_CSTR.as_ptr()
}

/// The directory of Lore's configuration for the user on this machine, or `None` where the user
/// has none.
pub fn user_directory() -> Option<PathBuf> {
    lore_base::directories::config_local_dir()
}

/// Return the path of the directory where the library keeps its per-user data
/// as a NUL-terminated string. The string is owned by the library and must not
/// be freed by the caller.
#[unsafe(no_mangle)]
pub extern "C" fn lore_user_directory() -> *const std::ffi::c_char {
    static CAPI_USER_DIRECTORY: LazyLock<CString> = LazyLock::new(|| {
        user_directory()
            .map_or_default(|path| CString::new(path.display().to_string()).unwrap_or_default())
    });

    CAPI_USER_DIRECTORY.as_c_str().as_ptr()
}

pub type LoreRepositoryMetadataGetArgs = crate::repository::LoreRepositoryMetadataGetArgs;

/// Retrieve repository metadata. Reads a single key, or all entries when no
/// key is given.
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_metadata_get(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryMetadataGetArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_metadata_get`.
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_metadata_get_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryMetadataGetArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRepositoryMetadataSetArgs = crate::repository::LoreRepositoryMetadataSetArgs;

/// Set repository metadata key-value pairs.
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_metadata_set(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryMetadataSetArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_metadata_set`.
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_metadata_set_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryMetadataSetArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRepositoryMetadataClearArgs = crate::repository::LoreRepositoryMetadataClearArgs;

/// Clear repository metadata keys. Clears all user-defined keys when none are
/// given.
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_metadata_clear(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryMetadataClearArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_metadata_clear`.
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_metadata_clear_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryMetadataClearArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRepositoryInstanceListArgs = crate::repository::LoreRepositoryInstanceListArgs;

/// List the registered instances of the repository, each through a
/// `LORE_EVENT_REPOSITORY_INSTANCE` event.
///
/// This call does not take a cancel yet.
///
/// The event's `vfs_type` field gives the instance's VFS. An ordinary instance
/// reports `LORE_REPOSITORY_INSTANCE_VFS_NONE`. An instance whose VFS can't be
/// read reports `LORE_REPOSITORY_INSTANCE_VFS_UNREADABLE`, and a
/// `LORE_EVENT_LOG` warning gives the reason. The call sends one warning for
/// each such instance. When the reason applies to the whole external root, for
/// example while the root is unavailable, the call sends one warning that
/// gives the count of those instances.
///
/// The event's `mount_state` field says whether the instance is mounted. Only
/// the Lore service knows which instances are mounted. When another process
/// runs the call, a virtual instance reports
/// `LORE_REPOSITORY_INSTANCE_MOUNT_STATE_UNKNOWN`.
///
/// A registration whose data is missing from the local store, malformed, or
/// can't be read is left out, and a `LORE_EVENT_LOG` warning counts those left
/// out of each kind.
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_instance_list(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryInstanceListArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_instance_list`.
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_instance_list_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryInstanceListArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRepositoryInstancePruneArgs = crate::repository::LoreRepositoryInstancePruneArgs;

/// Remove stale instances of the repository: those whose path no longer
/// exists, those whose path holds no checkout, and those whose path now holds
/// a repository naming a different current instance. Each removed instance is
/// reported through a `LORE_EVENT_REPOSITORY_INSTANCE` event whose `stale` field
/// gives the reason. A removed instance whose VFS can't be read reports
/// `LORE_REPOSITORY_INSTANCE_VFS_UNREADABLE`, and a `LORE_EVENT_LOG` warning
/// says why. `lore_repository_instance_list` describes these warnings. Also
/// removes each registration whose data is missing from
/// the local store or malformed, reported with `stale` 4, and, where it finds any,
/// then registers the current instance again where it has no registration.
///
/// A path is judged as this machine sees it. An instance in use on another
/// machine or in another container over the same store is
/// removed as well: it loses its current branch, current revision
/// and staged state, its files stay, and it then fails to open, so what it had
/// not committed is recovered only by hand. No other call removes the
/// registration of an instance other than the one it runs on.
///
/// Under `globals.dry_run` the call removes and registers nothing and still
/// reports each instance and registration it would remove.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, or for another call or process to let go of the instance's stores, before
/// each removal of a registration whose data is missing or malformed, before it examines each
/// registration, and before each stale one it removes. Each stale registration is removed with its
/// current branch, current revision and staged state, or kept with them, and each registration whose
/// data is missing or malformed is removed or kept; where the call removes the current instance's
/// own registration, it registers the instance again. The removals made are written, and each is
/// reported by its `LORE_EVENT_REPOSITORY_INSTANCE` event. On a virtual instance the call does not
/// take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_instance_prune(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryInstancePruneArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_instance_prune`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, or for another call or process to let go of the instance's stores, before
/// each removal of a registration whose data is missing or malformed, before it examines each
/// registration, and before each stale one it removes. Each stale registration is removed with its
/// current branch, current revision and staged state, or kept with them, and each registration whose
/// data is missing or malformed is removed or kept; where the call removes the current instance's
/// own registration, it registers the instance again. The removals made are written, and each is
/// reported by its `LORE_EVENT_REPOSITORY_INSTANCE` event. On a virtual instance the call does not
/// take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_instance_prune_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryInstancePruneArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRepositoryInstanceDeleteArgs = crate::repository::LoreRepositoryInstanceDeleteArgs;

/// Delete the current repository instance: unmount (if SWFS and in service),
/// deregister from the mutable store, and delete associated directories.
/// With `dry_run` set in `globals`, emits events describing what would be deleted
/// without performing any changes.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops before it changes anything; while it opens the
/// instance to deregister it, waiting for another call of the process that writes to the instance
/// or for another call or process to let go of the instance's stores; and once the instance is
/// open, just before the call removes the instance's registration: the instance is then whole and
/// keeps any registration it had. A stop before the call removes the registration may follow the
/// changes that opening an instance for writing makes, such as moving legacy file-based anchors to
/// the new records. From the removal of its registration, or of its files where the instance holds
/// its own store, the call runs to its end and reports its own status.
/// Deleting the files takes longer the more files the instance holds, and bounds the time from the
/// cancel to `LORE_EVENT_COMPLETE`. On a virtual instance the call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_instance_delete(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryInstanceDeleteArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_instance_delete`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops before it changes anything; while it opens the
/// instance to deregister it, waiting for another call of the process that writes to the instance
/// or for another call or process to let go of the instance's stores; and once the instance is
/// open, just before the call removes the instance's registration: the instance is then whole and
/// keeps any registration it had. A stop before the call removes the registration may follow the
/// changes that opening an instance for writing makes, such as moving legacy file-based anchors to
/// the new records. From the removal of its registration, or of its files where the instance holds
/// its own store, the call runs to its end and reports its own status.
/// Deleting the files takes longer the more files the instance holds, and bounds the time from the
/// cancel to `LORE_EVENT_COMPLETE`. On a virtual instance the call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_instance_delete_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryInstanceDeleteArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRepositoryInstanceMoveArgs = crate::repository::LoreRepositoryInstanceMoveArgs;

/// Move the current repository instance to a new path: update registry metadata
/// and remap mount (for SWFS in service context) or move directory (for regular
/// instances).
/// With `dry_run` set in `globals`, checks that the move can be made without performing it.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops only before it creates the first directory above the
/// target path: the instance is then where it was, registered there. From there it runs to its end
/// and reports its own status: it moves the instance, retrying while its files are in use, opens it
/// at the target path, waiting for another call or process that holds the instance's stores, and
/// records the new path, or moves the instance back. On a virtual instance the call does not take a
/// cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_instance_move(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryInstanceMoveArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_instance_move`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops only before it creates the first directory above the
/// target path: the instance is then where it was, registered there. From there it runs to its end
/// and reports its own status: it moves the instance, retrying while its files are in use, opens it
/// at the target path, waiting for another call or process that holds the instance's stores, and
/// records the new path, or moves the instance back. On a virtual instance the call does not take a
/// cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_instance_move_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryInstanceMoveArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRepositoryInstanceCloneArgs = crate::repository::LoreRepositoryInstanceCloneArgs;

/// Clone the current repository instance to `args->target_path`, sharing its data blocks where
/// the destination allows it, and register the clone as an instance of its own on the same
/// revision, branch and staged state. The clone holds the instance's and the store's locks while
/// it copies, so other calls on the instance, and calls from other processes on the store, that
/// open the store wait for it. An instance delete waits too, since it opens the store to deregister
/// the instance before it removes any file. An instance move renames the instance before it opens
/// the store, so a move makes the clone fail, or on Windows is refused while the clone lists one of
/// its directories. `LORE_EVENT_REPOSITORY_INSTANCE_CLONE_BEGIN` says how the clone is made, once the
/// instance's store and the destination have passed their checks and before any of the instance
/// is copied; a refusal before that, of the store or the destination, comes only with the
/// completion. Delivers `LORE_EVENT_REPOSITORY_INSTANCE_CLONE_PROGRESS` per phase, and each event
/// interval (`globals->event_interval_ms`) while it copies, and
/// `LORE_EVENT_REPOSITORY_INSTANCE_CLONE_COMPLETE`, which names the new instance.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops before it examines the instance, before it examines
/// each batch of up to 256 entries of one directory, before it removes each directory an
/// interrupted call to the same destination left, while it waits for another call of the process
/// that changes the instance or for another call or process to let go of the instance's stores,
/// before it writes the instance's modified-time records back, before it copies, before each entry
/// it copies, and before it places the copy at `args->target_path`. A stopped call removes what it
/// copied, as a call that fails does, and leaves nothing at `args->target_path` and no
/// registration. The batches being examined and the entries being copied when the cancel arrives,
/// which are finished first, and that removal, which takes minutes for a large tree, bound the time
/// from the cancel to `LORE_EVENT_COMPLETE`. From the placing of the copy the call runs to its end
/// and reports its own status. On a virtual instance the call does not take a cancel yet.
///
/// Fails with:
/// - error code 9 (not supported) for a clone that cannot share blocks while `args->allow_copy`
///   is zero, refused before anything is copied or, for an entry that turns out not to share
///   blocks, partway through the copy; and for an instance with a local store or a virtual
///   clone, whatever `args->allow_copy` is;
/// - error code 3 (invalid arguments) for a destination that exists before the clone moves into
///   place, names no directory, has no parent directory that can be resolved, has a name too
///   long for the directory the clone writes beside it, is nested in another instance or a
///   virtual clone's mount, or is where another live instance is registered (a registration the
///   local store can't read, which a `LORE_EVENT_LOG` warning counts, names none), and where a
///   path inside the copy is taken while the clone writes it;
/// - error code 4 (invalid path) where the instance's Lore directory lies outside its tree;
/// - error code 118 (oversized) for a copy the destination has no room for, and where a volume the
///   clone writes fills while it runs;
/// - error code 82 (file not found) where the instance, or an entry the clone needs, is moved or
///   removed while it is copied.
///
/// Failures every repository call can report, such as code 89 (repository not found), are
/// reported as for those calls; any other failure of the clone is internal.
///
/// A failure while the clone registers itself, after it is at `args->target_path`, leaves the
/// instance there; it registers itself when a write command next opens it. A failure before that
/// leaves nothing at `args->target_path`: the call returns once it has tried to remove what the
/// clone copied, which takes minutes for a large tree; what it cannot remove the next clone to the
/// same destination removes.
///
/// With `dry_run` set in `globals`, runs the checks that take no lock, sending
/// `LORE_EVENT_REPOSITORY_INSTANCE_CLONE_BEGIN` as the clone does, fails as the clone would where
/// one of those checks refuses it, and otherwise sends a
/// `LORE_EVENT_REPOSITORY_INSTANCE_CLONE_COMPLETE` with a zero instance ID, and writes nothing but
/// the probe files it removes again. The checks for
/// another live instance registered at the destination and for a branch to clone need the store,
/// so only the clone itself makes them.
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_instance_clone(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryInstanceCloneArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_instance_clone`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops before it examines the instance, before it examines
/// each batch of up to 256 entries of one directory, before it removes each directory an
/// interrupted call to the same destination left, while it waits for another call of the process
/// that changes the instance or for another call or process to let go of the instance's stores,
/// before it writes the instance's modified-time records back, before it copies, before each entry
/// it copies, and before it places the copy at `args->target_path`. A stopped call removes what it
/// copied, as a call that fails does, and leaves nothing at `args->target_path` and no
/// registration. The batches being examined and the entries being copied when the cancel arrives,
/// which are finished first, and that removal, which takes minutes for a large tree, bound the time
/// from the cancel to `LORE_EVENT_COMPLETE`. From the placing of the copy the call runs to its end
/// and reports its own status. On a virtual instance the call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_instance_clone_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryInstanceCloneArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRepositoryUpdatePathArgs = crate::repository::LoreRepositoryUpdatePathArgs;

/// Update the recorded path of the current repository instance to its present
/// location.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, or for another call or process to let go of the instance's stores, and
/// before it writes the registration, which then names the path it named before. The registration is
/// written whole. On a virtual instance the call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_update_path(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryUpdatePathArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_update_path`.
///
/// A cancel stops the call, as `lore_cancel` describes, and the call completes with
/// `LORE_ERROR_CODE_CANCELLED`. The call stops while it waits for another call of the process that
/// changes the instance, or for another call or process to let go of the instance's stores, and
/// before it writes the registration, which then names the path it named before. The registration is
/// written whole. On a virtual instance the call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_update_path_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryUpdatePathArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRepositoryConfigGetArgs = crate::repository::LoreRepositoryConfigGetArgs;

/// Read a configuration value of the current repository by key.
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_config_get(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryConfigGetArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Asynchronous version of `lore_repository_config_get`.
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_repository_config_get_async(
    globals: &LoreGlobalArgs,
    args: &LoreRepositoryConfigGetArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionTreeLoadArgs = crate::revision_tree::load::LoreRevisionTreeLoadArgs;

/// Open a memory-based revision tree handle on the given
/// `(store, repository, revision_hash)` tuple. `revision_hash == 0` opens an
/// empty tree suitable for committing an initial revision.
///
/// A cancel stops the call while it waits for the connection to the remote of the storage handle to
/// be established, and right before it loads a revision other than `0`. Stopped there, the call
/// registers no handle, sends no `LORE_EVENT_REVISION_TREE_LOADED`, and completes with
/// `LORE_ERROR_CODE_CANCELLED`. A connect the call waited for runs to its end without it, and a
/// later call takes the connection it established. Once the load of the revision has started, the
/// call takes no cancel: it completes as it does with no cancel and reports its own status. That
/// load, which can fetch from the remote, bounds the time from the cancel to `LORE_EVENT_COMPLETE`.
/// Apart from that connection, a cancel changes nothing a later call can observe.
///
/// The tree keeps the storage handle's claim on its stores for as long as it is
/// open, past `lore_storage_close` on that handle.
///
/// | Terminal event                       | Payload                                | Notes                                              |
/// |--------------------------------------|----------------------------------------|----------------------------------------------------|
/// | `LORE_EVENT_REVISION_TREE_LOADED`    | `lore_revision_tree_loaded_event_data_t` | Emitted on success carrying the opened handle id |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_load(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeLoadArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Open a memory-based revision tree handle (async variant).
///
/// A cancel stops the call while it waits for the connection to the remote of the storage handle to
/// be established, and right before it loads a revision other than `0`. Stopped there, the call
/// registers no handle, sends no `LORE_EVENT_REVISION_TREE_LOADED`, and completes with
/// `LORE_ERROR_CODE_CANCELLED`. A connect the call waited for runs to its end without it, and a
/// later call takes the connection it established. Once the load of the revision has started, the
/// call takes no cancel: it completes as it does with no cancel and reports its own status. That
/// load, which can fetch from the remote, bounds the time from the cancel to `LORE_EVENT_COMPLETE`.
/// Apart from that connection, a cancel changes nothing a later call can observe.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_load_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeLoadArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionTreeCloseArgs = crate::revision_tree::close::LoreRevisionTreeCloseArgs;

/// Release a memory-based revision tree handle.
///
/// This call does not take a cancel.
///
/// Subsequent calls against the same handle return `InvalidArguments`. The
/// call blocks until every in-flight op on the handle has paired its
/// decrement. Closing a tree on a storage handle that is already closed
/// flushes the stores, as `globals.sync_data` and `globals.fast_flush` ask,
/// once the eviction and compaction passes in flight on the immutable store
/// have given up and a verification in flight has ended, and completes once
/// the flush has finished. A failed flush still releases the handle, and
/// close returns the flush's error. With `skip_flush` set, close does not
/// flush: what no flush has written is lost once nothing holds the stores.
/// Closing the last tree releases what was keeping that handle's claim on its
/// stores.
///
/// | Terminal event                              | Payload                                       | Notes                                              |
/// |---------------------------------------------|-----------------------------------------------|----------------------------------------------------|
/// | `LORE_EVENT_REVISION_TREE_CLOSE_COMPLETE`   | `lore_revision_tree_close_complete_event_data_t` | Carries the caller id and the outcome           |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_close(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeCloseArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Release a memory-based revision tree handle (async variant).
///
/// This call does not take a cancel.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_close_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeCloseArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionTreeResolvePathArgs =
    crate::revision_tree::resolve_path::LoreRevisionTreeResolvePathArgs;

/// Resolve a UTF-8 path against a loaded revision tree to a node id. An empty
/// path resolves to the root node.
///
/// A cancel stops the call while it waits for a `lore_revision_tree_commit` on the handle to end,
/// and right before it walks a non-empty path. Stopped there, the call reports
/// `LORE_ERROR_CODE_CANCELLED` on its `LORE_EVENT_REVISION_TREE_RESOLVE_PATH_COMPLETE` and on
/// `LORE_EVENT_COMPLETE`. Once the walk has started, the call runs to its end and reports its own
/// status. The walk's reads of the tree for each component of the path, which can fetch from the
/// remote and run to their end, bound the time from the cancel to `LORE_EVENT_COMPLETE`. The handle
/// stays usable, and a cancel changes nothing a later call can observe.
///
/// | Terminal event                                       | Payload                                             | Notes                                                       |
/// |------------------------------------------------------|-----------------------------------------------------|-------------------------------------------------------------|
/// | `LORE_EVENT_REVISION_TREE_RESOLVE_PATH_COMPLETE`     | `lore_revision_tree_resolve_path_complete_event_data_t` | Carries the resolved node id and the per-call outcome   |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_resolve_path(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeResolvePathArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Resolve a UTF-8 path against a loaded revision tree (async variant).
///
/// A cancel stops the call while it waits for a `lore_revision_tree_commit` on the handle to end,
/// and right before it walks a non-empty path. Stopped there, the call reports
/// `LORE_ERROR_CODE_CANCELLED` on its `LORE_EVENT_REVISION_TREE_RESOLVE_PATH_COMPLETE` and on
/// `LORE_EVENT_COMPLETE`. Once the walk has started, the call runs to its end and reports its own
/// status. The walk's reads of the tree for each component of the path, which can fetch from the
/// remote and run to their end, bound the time from the cancel to `LORE_EVENT_COMPLETE`. The handle
/// stays usable, and a cancel changes nothing a later call can observe.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_resolve_path_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeResolvePathArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionTreeListChildrenArgs =
    crate::revision_tree::list_children::LoreRevisionTreeListChildrenArgs;

/// Stream the children of a directory node in a loaded revision tree.
///
/// A cancel stops the call while it waits for a `lore_revision_tree_commit` on the handle to end,
/// right before it reads the parent node and each node a link points to, right before it reads the
/// revision a link points to, right before it starts the listing, and before it reads each next
/// child, the end of the listing included. Stopped before
/// `LORE_EVENT_REVISION_TREE_LIST_CHILDREN_BEGIN`, the call reports `LORE_ERROR_CODE_CANCELLED`
/// there and on `LORE_EVENT_COMPLETE`. Stopped after it, the call reports no more children and
/// completes with `LORE_ERROR_CODE_CANCELLED`, a truncated listing, even when it had reported
/// every child. The reads in flight, which can fetch from the remote, run to their end and bound
/// the time from the cancel to `LORE_EVENT_COMPLETE`. The handle stays usable, and a cancel changes
/// nothing a later call can observe.
///
/// Moves and deletions on the same handle may run beside the listing: a child
/// moved away meanwhile may be left out, and a child may be reported twice. A
/// caller that needs each child once drops repeats by `node_id`. A listing the
/// tree gave up on under load, heavy changes beside it or a store asking it to
/// slow down, completes with `LORE_ERROR_CODE_SLOW_DOWN`, which a caller can retry.
///
/// | Terminal event                       | Payload                                | Notes                                                          |
/// |--------------------------------------|----------------------------------------|----------------------------------------------------------------|
/// | `LORE_EVENT_REVISION_TREE_CHILD`     | `lore_revision_tree_child_event_data_t` | One per child reached; an empty directory emits none before `Complete` |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_list_children(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeListChildrenArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Stream the children of a directory node (async variant).
///
/// A cancel stops the call while it waits for a `lore_revision_tree_commit` on the handle to end,
/// right before it reads the parent node and each node a link points to, right before it reads the
/// revision a link points to, right before it starts the listing, and before it reads each next
/// child, the end of the listing included. Stopped before
/// `LORE_EVENT_REVISION_TREE_LIST_CHILDREN_BEGIN`, the call reports `LORE_ERROR_CODE_CANCELLED`
/// there and on `LORE_EVENT_COMPLETE`. Stopped after it, the call reports no more children and
/// completes with `LORE_ERROR_CODE_CANCELLED`, a truncated listing, even when it had reported
/// every child. The reads in flight, which can fetch from the remote, run to their end and bound
/// the time from the cancel to `LORE_EVENT_COMPLETE`. The handle stays usable, and a cancel changes
/// nothing a later call can observe.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_list_children_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeListChildrenArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionTreeLinkListArgs =
    crate::revision_tree::link_list::LoreRevisionTreeLinkListArgs;

/// Stream the links of a loaded revision tree, one event per link, in the order the tree's link
/// list holds them.
///
/// This call does not take a cancel yet.
///
/// A link is a row of the link list whose node is a link node of the tree, not staged for
/// deletion, mounting the repository the row names; a row whose node is anything else is passed
/// over. Each event carries the link node, the linked repository, the revision the link list pins
/// it at, the stored branch (zero: the link follows the branch of the revision holding it), the
/// link flags and the folder the link node exposes, a node id of the revision the link node names.
/// Nothing is read from the linked repository, so the call reports no paths and no branch names.
/// Memory while the call runs is one row per row of the link list, those it passes over included.
/// Adds, deletions and pin moves on the same handle may run beside the call: a link they add or
/// delete meanwhile may be reported or not, and a link whose pin a `lore_revision_tree_modify` or
/// `lore_revision_tree_link_update` moves meanwhile may be reported with the revision, branch and
/// link flags of its row before the move and the folder its link node exposes after it. An
/// unknown or closed handle completes with `LORE_ERROR_CODE_INVALID_ARGUMENTS` and no event. A
/// link list or link node that cannot be read completes the call with `LORE_ERROR_CODE_INTERNAL`
/// after the events before it, or with `LORE_ERROR_CODE_SLOW_DOWN` where the store asked the read
/// to slow down, which a caller can retry.
///
/// | Terminal event                  | Payload                                | Notes                                           |
/// |---------------------------------|----------------------------------------|-------------------------------------------------|
/// | `LORE_EVENT_REVISION_TREE_LINK` | `lore_revision_tree_link_event_data_t` | One per link; none where the tree holds no link |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_link_list(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeLinkListArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Stream the links of a loaded revision tree (async variant).
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_link_list_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeLinkListArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionTreeNodeInfoArgs =
    crate::revision_tree::node_info::LoreRevisionTreeNodeInfoArgs;

/// Fetch the per-node record for a single node id in a loaded revision tree.
///
/// A cancel stops the call while it waits for a `lore_revision_tree_commit` on the handle to end,
/// and right before it reads the node. Stopped there, the call reports `LORE_ERROR_CODE_CANCELLED`
/// on its `LORE_EVENT_REVISION_TREE_NODE_INFO` and on `LORE_EVENT_COMPLETE`. Once it reads the
/// node, the call runs to its end and reports its own status. Its reads of the node and its name,
/// which can fetch from the remote, bound the time from the cancel to `LORE_EVENT_COMPLETE`. The
/// handle stays usable, and a cancel changes nothing a later call can observe.
///
/// | Terminal event                          | Payload                                     | Notes                                                          |
/// |-----------------------------------------|---------------------------------------------|----------------------------------------------------------------|
/// | `LORE_EVENT_REVISION_TREE_NODE_INFO`    | `lore_revision_tree_node_info_event_data_t` | Carries the node record, uniform across every node id (revision metadata: `lore_revision_tree_info`) |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_node_info(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeNodeInfoArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Fetch the per-node record for a single node id (async variant).
///
/// A cancel stops the call while it waits for a `lore_revision_tree_commit` on the handle to end,
/// and right before it reads the node. Stopped there, the call reports `LORE_ERROR_CODE_CANCELLED`
/// on its `LORE_EVENT_REVISION_TREE_NODE_INFO` and on `LORE_EVENT_COMPLETE`. Once it reads the
/// node, the call runs to its end and reports its own status. Its reads of the node and its name,
/// which can fetch from the remote, bound the time from the cancel to `LORE_EVENT_COMPLETE`. The
/// handle stays usable, and a cancel changes nothing a later call can observe.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_node_info_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeNodeInfoArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionTreeInfoArgs = crate::revision_tree::info::LoreRevisionTreeInfoArgs;

/// Fetch the loaded revision's record-level metadata (parents, creation
/// timestamp, author identity, metadata key count). Revision-scoped — no node id.
///
/// A cancel stops the call while it waits for a `lore_revision_tree_commit` on the handle to end,
/// and right before it reads the revision's metadata. Stopped there, the call reports
/// `LORE_ERROR_CODE_CANCELLED` on its `LORE_EVENT_REVISION_TREE_INFO` and on `LORE_EVENT_COMPLETE`.
/// Once that read has started, the call runs to its end and reports its own status. The read, which
/// can fetch from the remote, bounds the time from the cancel to `LORE_EVENT_COMPLETE`. The handle
/// stays usable, and a cancel changes nothing a later call can observe.
///
/// | Terminal event                     | Payload                                | Notes                                                   |
/// |------------------------------------|----------------------------------------|---------------------------------------------------------|
/// | `LORE_EVENT_REVISION_TREE_INFO`    | `lore_revision_tree_info_event_data_t` | Carries the revision record metadata for the handle     |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_info(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeInfoArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Fetch the loaded revision's record-level metadata (async variant).
///
/// A cancel stops the call while it waits for a `lore_revision_tree_commit` on the handle to end,
/// and right before it reads the revision's metadata. Stopped there, the call reports
/// `LORE_ERROR_CODE_CANCELLED` on its `LORE_EVENT_REVISION_TREE_INFO` and on `LORE_EVENT_COMPLETE`.
/// Once that read has started, the call runs to its end and reports its own status. The read, which
/// can fetch from the remote, bounds the time from the cancel to `LORE_EVENT_COMPLETE`. The handle
/// stays usable, and a cancel changes nothing a later call can observe.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_info_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeInfoArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionTreeNodePathArgs =
    crate::revision_tree::node_path::LoreRevisionTreeNodePathArgs;

/// Reconstruct the full UTF-8 path for a node id by walking parent pointers,
/// relative to the handle's own tree root.
///
/// A cancel stops the call while it waits for a `lore_revision_tree_commit` on the handle to end,
/// and right before it walks the node's parents. Stopped there, the call reports
/// `LORE_ERROR_CODE_CANCELLED` on its `LORE_EVENT_REVISION_TREE_NODE_PATH` and on
/// `LORE_EVENT_COMPLETE`. Once the walk has started, the call runs to its end and reports its own
/// status. The walk's reads of the tree for each level of the node's depth, which can fetch from
/// the remote and run to their end, bound the time from the cancel to `LORE_EVENT_COMPLETE`. The
/// handle stays usable, and a cancel changes nothing a later call can observe.
///
/// | Terminal event                       | Payload                                     | Notes                                                  |
/// |--------------------------------------|---------------------------------------------|--------------------------------------------------------|
/// | `LORE_EVENT_REVISION_TREE_NODE_PATH` | `lore_revision_tree_node_path_event_data_t` | Carries the path; the root resolves to the empty path  |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_node_path(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeNodePathArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Reconstruct the full UTF-8 path for a node id (async variant).
///
/// A cancel stops the call while it waits for a `lore_revision_tree_commit` on the handle to end,
/// and right before it walks the node's parents. Stopped there, the call reports
/// `LORE_ERROR_CODE_CANCELLED` on its `LORE_EVENT_REVISION_TREE_NODE_PATH` and on
/// `LORE_EVENT_COMPLETE`. Once the walk has started, the call runs to its end and reports its own
/// status. The walk's reads of the tree for each level of the node's depth, which can fetch from
/// the remote and run to their end, bound the time from the cancel to `LORE_EVENT_COMPLETE`. The
/// handle stays usable, and a cancel changes nothing a later call can observe.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_node_path_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeNodePathArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionTreeAddArgs = crate::revision_tree::add::LoreRevisionTreeAddArgs;

/// Add a batch of nodes to a loaded revision tree. An entry parents onto an existing node or onto
/// an earlier entry, so one call builds a subtree. Every entry is checked before any node is
/// created, so one bad entry rejects the call and creates nothing; the reason names the offending
/// entry's batch index, which a caller leaving `entry_id` at zero has no other way to identify. The
/// entry and the call report `LORE_ERROR_CODE_OVERSIZED` for a name longer than a node name may be
/// and for a link the tree's link list has no room for, and `LORE_ERROR_CODE_INVALID_ARGUMENTS` for
/// any other bad entry. A failure after those checks pass fails its entry with the code of the
/// State's failure, and the call with `LORE_ERROR_CODE_INTERNAL`, and may leave part of the batch
/// created. An entry the tree gave up on under load, in its checks or after, reports
/// `LORE_ERROR_CODE_SLOW_DOWN` instead. An entry parented onto a failed entry reports that entry's
/// code. The load is heavy concurrent change on the handle, or a store asking the tree to slow
/// down, and a caller can retry. The batch reports `LORE_ERROR_CODE_SLOW_DOWN` where every failed
/// entry did, cancelled entries aside.
///
/// A cancel stops the call while it waits for a `lore_revision_tree_commit` on the handle to end,
/// while it checks the entries, while it waits for the handle's moves permit to add its links, and
/// before the next entry it would add. The call then adds no more entries, waits for the entries it
/// started, which run to their end and report their own results, and reports each entry it did not
/// start with `LORE_ERROR_CODE_CANCELLED` on its `LORE_EVENT_REVISION_TREE_ADD_COMPLETE`, an entry
/// parented onto a failed entry with that entry's code. The batch and the call report the code they
/// report for an entry that failed otherwise where one did, `LORE_ERROR_CODE_INTERNAL` where none
/// did and staging a moved directory fails, and `LORE_ERROR_CODE_CANCELLED` otherwise. A call
/// stopped while it waits for the commit or checks the entries leaves the tree untouched, and a
/// call stopped later, even before it adds an entry, stages the moves queued on the handle. A call
/// that had started every entry reports its own status. The entries in flight bound the time from
/// the cancel to `LORE_EVENT_COMPLETE`, including the wait of an entry that restores a node below
/// an added directory for the handle's moves permit, which a `lore_revision_tree_delete` or
/// `lore_revision_tree_move` holds for its batch, another add holds while it restores a node, an
/// add or a `lore_revision_tree_link_add` while it adds its links, a `lore_revision_tree_modify` or
/// a `lore_revision_tree_link_update` while it moves pins, and an add, a link add, a modify or a
/// link update while it stages moves. So does staging the moves of directories moved on the handle
/// that the climbs of added entries, of this call or another, queued, which first waits for that
/// permit and runs to its end. Where no entry failed otherwise, the tree then holds exactly the
/// entries reported added, never one without its parent, as after the same call made with only
/// those entries. The handle stays usable. Apart from content its reads fetch from the remote into
/// the local store, the call changes nothing on disk. To finish the batch, a caller adds the
/// entries reported cancelled, naming the parent of one whose parent was added by the node id that
/// parent's event gave.
///
/// A link entry adds the link node and its row in the tree's link list together, so
/// `lore_revision_tree_link_list` reports the link and the commit records it, for push and branch
/// creation to follow. Its `address` holds the revision the link pins as its hash and the linked
/// repository as its context, and the link exposes the whole linked repository. Where the tree
/// already mounts that repository, the link takes the branch and link flags of those mounts, and
/// the entry must pin their revision; elsewhere the link follows the branch of the revision holding
/// it and carries no link flags. A row of the link list whose node is not a link, such as one a
/// revision written by an earlier release holds, is no mount: an entry whose link differs from that
/// row in revision, branch or link flags passes the checks, and `lore_revision_tree_commit` then
/// fails with `LORE_ERROR_CODE_INTERNAL`, its error detail carrying the message of
/// `LORE_ERROR_CODE_LINK_PINS_DIVERGE`. Where the tree's mounts of one repository disagree, as a
/// revision written before they had to agree can hold them, an entry that agrees with the first of
/// those mounts in the link list passes the checks, and `lore_revision_tree_commit` then fails the
/// same way. The checks do not compare a link's repository with the repository of the revision it
/// pins: the local store finds a revision by its hash alone, so an entry pinning a revision of
/// another repository passes them where the local store holds that revision. Entries linking one
/// repository must pin one revision. The checks read the revision a link pins, once per linked
/// repository, and reject an entry naming the zero repository or pinning the zero revision, one
/// pinning a revision the store does not hold, and one linking the tree's own repository. Where the
/// tree does not mount the linked repository yet, they also follow the links of the pinned
/// revision, and of the revisions those reach, and reject an entry reaching a revision the store
/// does not hold or one that links the tree's repository. A revision they cannot read for another
/// reason rejects the batch with the code of the read on the entry, and the call with
/// `LORE_ERROR_CODE_INTERNAL`, or `LORE_ERROR_CODE_SLOW_DOWN` where the store asked the read to
/// slow down. A link entry whose name a link staged for deletion holds restores that link with its
/// new target, its row registered as for a new link. A batch adds its links after its other
/// entries, one after another, under the handle's moves permit, which a `lore_revision_tree_delete`
/// or `lore_revision_tree_move` holds for its batch and a `lore_revision_tree_modify` or
/// `lore_revision_tree_link_update` while it moves pins, so a delete finds each link with its row
/// or neither. Where the tree's mounts of a linked repository, or the revision, branch, link flags or
/// exposed folder of one, are no longer those the checks read once the call holds the permit, as
/// after another call adds, deletes or restores a mount or moves its pin, the link entries of that
/// repository fail with `LORE_ERROR_CODE_SLOW_DOWN`, which a caller can retry, before any link of
/// the batch is added. A link list that cannot be written then fails each link the batch added,
/// which stays in the tree without its row. A link whose restore lands and then fails while the
/// call marks the folders above it changed, such as on a slow-down or a block that cannot be read,
/// also stays in the tree without its row, pinning the new revision and keeping the node id of the
/// folder it exposed before, read in the revision it now pins. Entries under separate parents are
/// created concurrently, but allocating a node slot is serialized per loaded tree.
///
/// A revision tree does not support content stored with its holes skipped
/// (`skip_holes` on `lore_storage_put_file` or `lore_storage_put_file_resolved`),
/// and this call does not refuse an address naming such content: FUSE reads of
/// the file fail, and status reports the file modified whenever a scan hashes it.
///
/// | Terminal event                            | Payload                                          | Notes                                                    |
/// |-------------------------------------------|--------------------------------------------------|----------------------------------------------------------|
/// | `LORE_EVENT_REVISION_TREE_ADD_COMPLETE`   | `lore_revision_tree_add_complete_event_data_t`   | One per entry, carrying its `entry_id`                    |
/// | `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE` | `lore_revision_tree_batch_complete_event_data_t` | Exactly one, carrying the `batch_id` and the call's outcome |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_add(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeAddArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Add a batch of nodes to a loaded revision tree (async variant).
///
/// A cancel stops the call while it waits for a `lore_revision_tree_commit` on the handle to end,
/// while it checks the entries, while it waits for the handle's moves permit to add its links, and
/// before the next entry it would add. The call then adds no more entries, waits for the entries it
/// started, which run to their end and report their own results, and reports each entry it did not
/// start with `LORE_ERROR_CODE_CANCELLED` on its `LORE_EVENT_REVISION_TREE_ADD_COMPLETE`, an entry
/// parented onto a failed entry with that entry's code. The batch and the call report the code they
/// report for an entry that failed otherwise where one did, `LORE_ERROR_CODE_INTERNAL` where none
/// did and staging a moved directory fails, and `LORE_ERROR_CODE_CANCELLED` otherwise. A call
/// stopped while it waits for the commit or checks the entries leaves the tree untouched, and a
/// call stopped later, even before it adds an entry, stages the moves queued on the handle. A call
/// that had started every entry reports its own status. The entries in flight bound the time from
/// the cancel to `LORE_EVENT_COMPLETE`, including the wait of an entry that restores a node below
/// an added directory for the handle's moves permit, which a `lore_revision_tree_delete` or
/// `lore_revision_tree_move` holds for its batch, another add holds while it restores a node, an
/// add or a `lore_revision_tree_link_add` while it adds its links, a `lore_revision_tree_modify` or
/// a `lore_revision_tree_link_update` while it moves pins, and an add, a link add, a modify or a
/// link update while it stages moves. So does staging the moves of directories moved on the handle
/// that the climbs of added entries, of this call or another, queued, which first waits for that
/// permit and runs to its end. Where no entry failed otherwise, the tree then holds exactly the
/// entries reported added, never one without its parent, as after the same call made with only
/// those entries. The handle stays usable. Apart from content its reads fetch from the remote into
/// the local store, the call changes nothing on disk. To finish the batch, a caller adds the
/// entries reported cancelled, naming the parent of one whose parent was added by the node id that
/// parent's event gave.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_add_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeAddArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionTreeLinkAddArgs = crate::revision_tree::link_add::LoreRevisionTreeLinkAddArgs;

/// Add a batch of links to a loaded revision tree, each with the revision it pins, the branch it
/// follows, its link flags and the folder it exposes as its entry gives them. The call is
/// `lore_revision_tree_add` with every entry a link whose row in the tree's link list the entry
/// gives rather than takes by default: each link node and its row are added together, under the
/// same checks, atomicity and reports, each entry on `LORE_EVENT_REVISION_TREE_ADD_COMPLETE` and
/// the call on `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE`. An entry's parent is an existing
/// directory. Beyond the checks the add makes of a link entry, an entry is rejected with
/// `LORE_ERROR_CODE_INVALID_ARGUMENTS` where its link flags hold a bit other than bit 0, where its
/// `source_node_id` is not a folder of the revision it pins, and where the tree already mounts its
/// repository, or another entry of the batch links it, with another branch or link flags. As for
/// the add, a row of the link list whose node is not a link is no mount: an entry whose revision,
/// branch or link flags differ from that row's passes the checks, and
/// `lore_revision_tree_commit` then fails with `LORE_ERROR_CODE_INTERNAL`, its error detail
/// carrying the message of `LORE_ERROR_CODE_LINK_PINS_DIVERGE`. As for the add too, where the
/// tree's mounts of one repository disagree, an entry that agrees with the first of those mounts in
/// the link list passes the checks, and `lore_revision_tree_commit` then fails the same way. As for
/// the add, an entry pinning a revision of another repository than it names passes the checks
/// where the local store holds that revision, and the entries of a repository whose mounts another
/// call changed after the checks fail with `LORE_ERROR_CODE_SLOW_DOWN` before any link of the batch
/// is added.
///
/// A cancel stops the call while it waits for a `lore_revision_tree_commit` on the handle to end,
/// while it checks the entries, while it waits for the handle's moves permit, and before the next
/// entry it would add. Stopped while it waits for the commit or checks the entries, the call adds
/// nothing and reports every entry with `LORE_ERROR_CODE_CANCELLED`. Stopped later, it adds no more
/// links, registers the rows of those it added, reports each entry it did not start with
/// `LORE_ERROR_CODE_CANCELLED`, and stages the moves queued on the handle, as
/// `lore_revision_tree_add` does; the batch and the call report as the add's do. Where no entry
/// failed otherwise, the tree then holds exactly the links reported added, each with its row. The
/// handle stays usable. Apart from content its reads fetch from the remote into the local store,
/// the call changes nothing on disk.
///
/// | Terminal event                            | Payload                                          | Notes                                                    |
/// |-------------------------------------------|--------------------------------------------------|----------------------------------------------------------|
/// | `LORE_EVENT_REVISION_TREE_ADD_COMPLETE`   | `lore_revision_tree_add_complete_event_data_t`   | One per entry, carrying its `entry_id`                    |
/// | `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE` | `lore_revision_tree_batch_complete_event_data_t` | Exactly one, carrying the `batch_id` and the call's outcome |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_link_add(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeLinkAddArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Add a batch of links to a loaded revision tree (async variant).
///
/// A cancel stops the call while it waits for a `lore_revision_tree_commit` on the handle to end,
/// while it checks the entries, while it waits for the handle's moves permit, and before the next
/// entry it would add, as it stops `lore_revision_tree_link_add`.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_link_add_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeLinkAddArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionTreeDeleteArgs = crate::revision_tree::delete::LoreRevisionTreeDeleteArgs;

/// Remove a batch of subtrees from a loaded revision tree. Each entry names a
/// subtree root and removes it whole, transitive children included. Every entry is
/// checked before any node is touched, so one bad entry rejects the call and leaves
/// every subtree in place; the reason names the offending entry's batch index,
/// which a caller leaving `entry_id` at zero has no other way to identify. A
/// failure after those checks pass fails its entry with the code of the State's
/// failure, and the call with `LORE_ERROR_CODE_INTERNAL`, and may leave part of the
/// batch removed. An entry the tree gave up on under load, heavy concurrent change
/// on the handle or a store asking it to slow down, reports
/// `LORE_ERROR_CODE_SLOW_DOWN` instead, which a caller can retry. The batch reports
/// `LORE_ERROR_CODE_SLOW_DOWN` where every failed entry did.
///
/// A cancel stops the call while it waits for a `lore_revision_tree_commit` on the handle to end,
/// while it waits for the handle's moves permit, which another `lore_revision_tree_delete` or a
/// `lore_revision_tree_move` holds for its batch, a `lore_revision_tree_add` while it restores a
/// node below an added directory, an add or a `lore_revision_tree_link_add` while it adds its
/// links, a `lore_revision_tree_modify` or a `lore_revision_tree_link_update` while it moves pins,
/// and an add, a link add, a modify or a link update while it stages moves, and while it checks
/// the entries and their subtrees. Stopped there, the call removes nothing and reports each entry
/// with `LORE_ERROR_CODE_CANCELLED` on its `LORE_EVENT_REVISION_TREE_DELETE_COMPLETE`, an entry
/// whose subtree check had failed with that failure's code. The batch and the call report
/// the code they report for an entry that failed otherwise where one did, and
/// `LORE_ERROR_CODE_CANCELLED` otherwise. Once it starts to remove, the call takes no cancel: it
/// removes the whole batch, stages the moves of directories moved on the handle that the climbs of
/// this call or another queued, and every entry, the batch and the call report what they report
/// with no cancel. The subtrees the batch removes and those moves bound the time from the cancel to
/// `LORE_EVENT_COMPLETE`. The handle stays usable, and apart from content its reads fetch from the
/// remote into the local store, the call changes nothing on disk. To finish a cancelled batch, a
/// caller makes the call again.
///
/// A node the loaded revision holds is **staged** for deletion and stays in the
/// tree: it keeps its name and its place among its siblings, still lists through
/// `lore_revision_tree_list_children`, and reports
/// `LORE_NODE_STAGED_ACTION_DELETE` in its `staged_action`. The commit that
/// freezes the tree is what drops it. A node added through this handle is in no
/// revision yet, so it leaves the tree outright instead: it stops being listed,
/// `lore_revision_tree_node_info` answers for it as for a freed id, and the next
/// commit that goes ahead frees its node id. A link is removed as one node — its
/// subtree belongs to the linked repository's tree. The row of every link node the
/// call removes, an entry's own or one below it, leaves the tree's link list, so
/// `lore_revision_tree_link_list` reports it no more and the commit registers it no
/// more; a link node with no row in the list is removed as any node is.
///
/// A staged deletion is reversible: `lore_revision_tree_add` of the same name
/// under the same parent with the same kind restores the node. A zero
/// `address.context` on that add preserves the node's `file_id`; supplying one
/// replaces it, as on `lore_revision_tree_modify`. Only the named node comes back
/// — restoring a directory leaves its children staged for deletion, so each has to
/// be added back in turn. An added node that left the tree is not restorable:
/// adding its name again creates a new node. A link node restored so comes back with
/// its row in the link list, pinned as the add gives it, so
/// `lore_revision_tree_link_list` reports it and the commit registers it.
///
/// Each entry's subtree is checked before any of it is staged: an added directory
/// in it holding a live node the loaded revision holds, moved there, fails the
/// entry with `LORE_ERROR_CODE_INTERNAL`, and the entry changes nothing. Staging
/// fans out one depth level at a time over at most one task per processor. Each
/// added subtree is then detached from its directory in one step; detaches from
/// one directory run one after another. Memory while the call runs is proportional to
/// the entry count times the tasks the work spreads over, plus two adjacent depth
/// levels of the tracked subtrees being removed, plus one record per added subtree
/// root found and one per link node reached, plus, while an entry's subtree is
/// checked, its directories still to walk. Entries report in entry order once the
/// whole batch has been walked. The root cannot be deleted, and an entry whose
/// ancestor another entry deletes is rejected rather than removed twice.
///
/// A delete or move call waits for any other delete or move call on the same handle to finish, so
/// they apply one after the other, each checking its entries against the tree the one before left.
/// An add or a `lore_revision_tree_link_add` waits for such a call before it adds its links, and
/// a `lore_revision_tree_modify` or a `lore_revision_tree_link_update` before it moves pins, and
/// such a call waits for those links and pins.
///
/// | Terminal event                              | Payload                                           | Notes                                                    |
/// |---------------------------------------------|---------------------------------------------------|----------------------------------------------------------|
/// | `LORE_EVENT_REVISION_TREE_DELETE_COMPLETE`  | `lore_revision_tree_delete_complete_event_data_t` | One per entry, carrying its `entry_id` and `node_count`   |
/// | `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE`   | `lore_revision_tree_batch_complete_event_data_t`  | Exactly one, carrying the `batch_id` and the call's outcome |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_delete(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeDeleteArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Remove a batch of subtrees from a loaded revision tree (async variant).
///
/// A cancel stops the call while it waits for a `lore_revision_tree_commit` on the handle to end,
/// while it waits for the handle's moves permit, which another `lore_revision_tree_delete` or a
/// `lore_revision_tree_move` holds for its batch, a `lore_revision_tree_add` while it restores a
/// node below an added directory, an add or a `lore_revision_tree_link_add` while it adds its
/// links, a `lore_revision_tree_modify` or a `lore_revision_tree_link_update` while it moves pins,
/// and an add, a link add, a modify or a link update while it stages moves, and while it checks
/// the entries and their subtrees. Stopped there, the call removes nothing and reports each entry
/// with `LORE_ERROR_CODE_CANCELLED` on its `LORE_EVENT_REVISION_TREE_DELETE_COMPLETE`, an entry
/// whose subtree check had failed with that failure's code. The batch and the call report
/// the code they report for an entry that failed otherwise where one did, and
/// `LORE_ERROR_CODE_CANCELLED` otherwise. Once it starts to remove, the call takes no cancel: it
/// removes the whole batch, stages the moves of directories moved on the handle that the climbs of
/// this call or another queued, and every entry, the batch and the call report what they report
/// with no cancel. The subtrees the batch removes and those moves bound the time from the cancel to
/// `LORE_EVENT_COMPLETE`. The handle stays usable, and apart from content its reads fetch from the
/// remote into the local store, the call changes nothing on disk. To finish a cancelled batch, a
/// caller makes the call again.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_delete_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeDeleteArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionTreeModifyArgs = crate::revision_tree::modify::LoreRevisionTreeModifyArgs;

/// Rewrite a batch of file nodes' `mode`, `size` and `address` in a loaded revision
/// tree, and move the pins of the links it names. Every entry is checked before any node is
/// rewritten, so one bad entry rejects the call and leaves every target untouched; the reason
/// names the offending entry's batch index, which a caller leaving `entry_id` at zero has no
/// other way to identify. A failure after those checks pass fails its entry with
/// the code of the State's failure, and the call with `LORE_ERROR_CODE_INTERNAL`,
/// and may leave part of the batch rewritten. An entry the tree gave up on under
/// load, a store asking it to slow down, reports `LORE_ERROR_CODE_SLOW_DOWN`
/// instead, which a caller can retry. The batch reports `LORE_ERROR_CODE_SLOW_DOWN`
/// where every failed entry did, cancelled entries aside.
///
/// A cancel stops the call while it waits for a `lore_revision_tree_commit` on the handle to end,
/// while it checks the entries, before the next file entry it would rewrite, while it waits for the
/// handle's moves permit to move pins, and before the next linked repository whose pin it would
/// move. The call then rewrites no more entries and moves no more pins, waits for the entries it
/// started, which run to their end and report their own results, registers the rows of the mounts
/// it moved, and reports each entry it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_REVISION_TREE_MODIFY_COMPLETE`. The batch and the call report the code they report
/// for an entry that failed otherwise where one did, `LORE_ERROR_CODE_INTERNAL` where none did and
/// staging a moved directory fails, and `LORE_ERROR_CODE_CANCELLED` otherwise. A call stopped while
/// it waits for the commit or checks the entries leaves the tree untouched, and a call stopped
/// later, even before it rewrites an entry, stages the moves queued on the handle. A call that had
/// started every entry reports its own status. The entries in flight bound the time from the cancel
/// to `LORE_EVENT_COMPLETE`. So does staging the moves of directories moved on the handle that the
/// climbs of rewritten entries, of this call or another, queued, which runs to its end and first
/// waits for the handle's moves permit, which a `lore_revision_tree_delete` or
/// `lore_revision_tree_move` holds for its batch, an add holds while it restores a node, an add or
/// a `lore_revision_tree_link_add` while it adds its links, a modify or a
/// `lore_revision_tree_link_update` while it moves pins, and an add, a link add, a modify or a link
/// update while it stages such moves. Where no entry failed otherwise and the staging succeeded,
/// the tree then holds exactly the entries reported rewritten, each link entry's pin moved on
/// every mount of its repository, as after the same call made with only those entries. The handle
/// stays usable. Apart from content its reads fetch from the remote into the local store, the call
/// changes nothing on disk. To finish the batch, a caller rewrites the
/// entries reported cancelled.
///
/// A directory is not modifiable: its size and address are derived at commit. For a file, a zero
/// `address.context` preserves the node's existing file id rather than generating one, which is
/// the opposite of `lore_revision_tree_add` — the node already has an identity, and replacing
/// it would record the edit as a move. An entry's `mode` replaces bits 0 to 12 of
/// the file's, and the node keeps bits 13 to 15, which Lore reserves. A file added
/// or moved through this handle stays an addition or a move, which the commit
/// records with the new content. File entries touch no parent or sibling chain, so they apply
/// concurrently.
///
/// An entry naming a link node moves the pin of its linked repository: `address.hash` is the
/// revision of the linked repository the link moves to, and a zero `address.context` keeps the
/// linked repository. The link keeps its mode and stores no size. Every mount of that repository
/// the tree holds moves, its link node and its row in the tree's link list together, so
/// `lore_revision_tree_link_list` reports the new revision and the commit records it. Each mount
/// keeps its stored branch and link flags, and exposes the folder it exposed before, found again by
/// path in the new revision. Each moved link node reports `LORE_NODE_STAGED_ACTION_MODIFY`, or
/// still `LORE_NODE_STAGED_ACTION_ADD` or `LORE_NODE_STAGED_ACTION_MOVE` where it is staged so.
/// Entries naming mounts of one linked repository must move it to one revision, and it moves once.
/// The checks read the revision each linked repository moves to, and each revision its mounts pin,
/// once per batch. They reject with `LORE_ERROR_CODE_INVALID_ARGUMENTS` a link node with no row in
/// the link list, a zero revision, an `address.context` naming another repository than the link's,
/// a link of the tree's own repository, a revision the store does not hold, a revision that links
/// the tree's own repository, a revision whose links, or those of the revisions they reach, reach a
/// revision the store does not hold or one that links the tree's repository, and a mount whose
/// folder's path is not a folder in the new revision. A revision they cannot read for another
/// reason rejects the batch with the code of the read on the entry, and the call with
/// `LORE_ERROR_CODE_INTERNAL`, or `LORE_ERROR_CODE_SLOW_DOWN` where the store asked the read to
/// slow down. A mount whose pin moves and whose link node exposes no folder of the revision it pins
/// rejects the batch with `LORE_ERROR_CODE_NODE_NOT_FOUND` on the entry and
/// `LORE_ERROR_CODE_INTERNAL` on the call.
/// The checks do not compare a linked repository with the repository of the revision it moves to:
/// the local store finds a revision by its hash alone. A row of the link list whose node is not a
/// link of its repository is no mount and keeps its pin, and where that pin differs from the
/// mounts', `lore_revision_tree_commit` then fails with `LORE_ERROR_CODE_INTERNAL`, its error
/// detail carrying the message of `LORE_ERROR_CODE_LINK_PINS_DIVERGE`. The commit fails the same
/// way where the tree's mounts of one repository disagree on branch or link flags, which each
/// keeps. The pins move after the file entries, one linked repository after another, under the
/// handle's moves permit, which a `lore_revision_tree_delete` or `lore_revision_tree_move` holds
/// for its batch, so a delete finds each link with its row or neither. Where the mounts of a
/// repository, or the revision, branch, link flags or exposed folder of one, are no longer those
/// the checks read once the call holds the permit, as after another call adds, deletes or restores
/// a mount or moves its pin, the entries naming the repository fail with
/// `LORE_ERROR_CODE_SLOW_DOWN`, which a caller can retry, before any mount of it moves. A failure
/// while a repository's mounts move fails those entries too: the mounts moved before keep the new
/// pin, the others the old, and the commit refuses the rows that disagree until a later call moves
/// them all.
///
/// A revision tree does not support content stored with its holes skipped
/// (`skip_holes` on `lore_storage_put_file` or `lore_storage_put_file_resolved`),
/// and this call does not refuse an address naming such content: FUSE reads of
/// the file fail, and status reports the file modified whenever a scan hashes it.
///
/// | Terminal event                              | Payload                                           | Notes                                                    |
/// |---------------------------------------------|---------------------------------------------------|----------------------------------------------------------|
/// | `LORE_EVENT_REVISION_TREE_MODIFY_COMPLETE`  | `lore_revision_tree_modify_complete_event_data_t` | One per entry, carrying its `entry_id`                    |
/// | `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE`   | `lore_revision_tree_batch_complete_event_data_t`  | Exactly one, carrying the `batch_id` and the call's outcome |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_modify(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeModifyArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Rewrite a batch of file nodes, and move the pins of the links it names, in a loaded revision
/// tree (async variant).
///
/// A cancel stops the call while it waits for a `lore_revision_tree_commit` on the handle to end,
/// while it checks the entries, before the next file entry it would rewrite, while it waits for the
/// handle's moves permit to move pins, and before the next linked repository whose pin it would
/// move. The call then rewrites no more entries and moves no more pins, waits for the entries it
/// started, which run to their end and report their own results, registers the rows of the mounts
/// it moved, and reports each entry it did not start with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_REVISION_TREE_MODIFY_COMPLETE`. The batch and the call report the code they report
/// for an entry that failed otherwise where one did, `LORE_ERROR_CODE_INTERNAL` where none did and
/// staging a moved directory fails, and `LORE_ERROR_CODE_CANCELLED` otherwise. A call stopped while
/// it waits for the commit or checks the entries leaves the tree untouched, and a call stopped
/// later, even before it rewrites an entry, stages the moves queued on the handle. A call that had
/// started every entry reports its own status. The entries in flight bound the time from the cancel
/// to `LORE_EVENT_COMPLETE`. So does staging the moves of directories moved on the handle that the
/// climbs of rewritten entries, of this call or another, queued, which runs to its end and first
/// waits for the handle's moves permit, which a `lore_revision_tree_delete` or
/// `lore_revision_tree_move` holds for its batch, an add holds while it restores a node, an add or
/// a `lore_revision_tree_link_add` while it adds its links, a modify or a
/// `lore_revision_tree_link_update` while it moves pins, and an add, a link add, a modify or a link
/// update while it stages such moves. Where no entry failed otherwise and the staging succeeded,
/// the tree then holds exactly the entries reported rewritten, each link entry's pin moved on
/// every mount of its repository, as after the same call made with only those entries. The handle
/// stays usable. Apart from content its reads fetch from the remote into the local store, the call
/// changes nothing on disk. To finish the batch, a caller rewrites the
/// entries reported cancelled.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_modify_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeModifyArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionTreeLinkUpdateArgs =
    crate::revision_tree::link_update::LoreRevisionTreeLinkUpdateArgs;

/// Set the revision a link pins, the branch of the linked repository it follows and its link flags,
/// on every mount of the linked repository of each link node a batch names. The call is
/// `lore_revision_tree_modify` with every entry naming a link node and giving the branch and link
/// flags beside the revision: every mount of the repository takes all three in its row of the
/// tree's link list and the revision in its link node, and exposes the folder it exposed before,
/// found again by path in the new revision. A path that is not a folder there rejects the
/// batch. Each mount whose revision, branch or link flags change reports
/// `LORE_NODE_STAGED_ACTION_MODIFY`, or still `LORE_NODE_STAGED_ACTION_ADD` or
/// `LORE_NODE_STAGED_ACTION_MOVE` where it is staged so, and the commit records the change. The
/// call makes the modify's checks and keeps its atomicity, and reports each entry on
/// `LORE_EVENT_REVISION_TREE_MODIFY_COMPLETE` and the call on
/// `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE`, as the modify does. A branch of zero follows the
/// branch of the revision holding the link. Beyond the checks the modify makes of a link entry, an
/// entry is rejected with `LORE_ERROR_CODE_INVALID_ARGUMENTS` where its node is not a link, where
/// its link flags hold a bit other than bit 0, and where another entry of the batch naming a mount
/// of the same repository gives another branch or link flags. As for the modify, where another call
/// changes a mount of the repository after the checks, the entries naming it fail with
/// `LORE_ERROR_CODE_SLOW_DOWN` before any mount of it moves, and a failure while its mounts move
/// leaves those moved before with the new revision, branch and link flags, the others with their
/// old. The folder a mount exposes does not change; to expose another, a caller deletes the link
/// and adds it again. A row of the link list whose node is not a link of its repository keeps its
/// pin, branch and flags, and where they differ from the mounts', `lore_revision_tree_commit` then
/// fails with `LORE_ERROR_CODE_INTERNAL`, as for the modify.
///
/// A cancel stops the call while it waits for a `lore_revision_tree_commit` on the handle to end,
/// while it checks the entries, while it waits for the handle's moves permit, and before the next
/// linked repository whose pin it would move. Stopped while it waits for the commit or checks the
/// entries, the call moves nothing and reports every entry with `LORE_ERROR_CODE_CANCELLED`.
/// Stopped later, it moves no more pins, registers the rows of the mounts it moved, reports each
/// entry it did not start with `LORE_ERROR_CODE_CANCELLED`, and stages the moves queued on the
/// handle, as `lore_revision_tree_modify` does; the batch and the call report as the modify's do.
/// Where no entry failed otherwise, the tree then holds exactly the pins reported moved, each on
/// every mount of its repository with its row. The handle stays usable. Apart from content its
/// reads fetch from the remote into the local store, the call changes nothing on disk.
///
/// | Terminal event                              | Payload                                           | Notes                                                    |
/// |---------------------------------------------|---------------------------------------------------|----------------------------------------------------------|
/// | `LORE_EVENT_REVISION_TREE_MODIFY_COMPLETE`  | `lore_revision_tree_modify_complete_event_data_t` | One per entry, carrying its `entry_id`                    |
/// | `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE`   | `lore_revision_tree_batch_complete_event_data_t`  | Exactly one, carrying the `batch_id` and the call's outcome |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_link_update(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeLinkUpdateArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Set the revision, branch and link flags of linked repositories in a loaded revision tree (async
/// variant).
///
/// A cancel stops the call while it waits for a `lore_revision_tree_commit` on the handle to end,
/// while it checks the entries, while it waits for the handle's moves permit, and before the next
/// linked repository whose pin it would move, as it stops `lore_revision_tree_link_update`.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_link_update_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeLinkUpdateArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionTreeMoveArgs = crate::revision_tree::move_node::LoreRevisionTreeMoveArgs;

/// Move a batch of nodes to new parents and/or new names in a loaded revision tree. An
/// entry naming the node's current parent renames it where it is. Every entry is checked
/// before any node is moved, so one bad entry rejects the call and leaves every node where
/// it was; the reason names the offending entry's batch index, which a caller leaving
/// `entry_id` at zero has no other way to identify. The entry and the call report
/// `LORE_ERROR_CODE_OVERSIZED` for a name longer than a node name may be, and
/// `LORE_ERROR_CODE_INVALID_ARGUMENTS` for any other bad entry. A failure after those
/// checks pass fails its entry with the code of the State's failure, and the call with
/// `LORE_ERROR_CODE_INTERNAL`, and may leave earlier entries applied. An entry the tree
/// gave up on under load, in its checks or after, reports `LORE_ERROR_CODE_SLOW_DOWN`
/// instead. The load is heavy concurrent change on the handle, or a store asking the tree
/// to slow down, and a caller can retry. The batch reports `LORE_ERROR_CODE_SLOW_DOWN`
/// where every failed entry did.
///
/// A cancel stops the call while it waits for a `lore_revision_tree_commit` on the handle to end,
/// while it waits for the handle's moves permit, which another move or a
/// `lore_revision_tree_delete` holds for its batch, an add holds while it restores a node, an add
/// or a `lore_revision_tree_link_add` while it adds its links, a `lore_revision_tree_modify` or a
/// `lore_revision_tree_link_update` while it moves pins, and an add, a link add, a modify or a link
/// update while it stages moves, and while it checks the entries. Stopped there, the call moves
/// nothing and reports each entry with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_REVISION_TREE_MOVE_COMPLETE`, and so do the batch and the call. Once its first entry
/// applies, the call takes no cancel: the apply runs to its end, moving the whole batch and staging
/// the moves of directories moved on the handle that its moves or another call's queued, and every
/// entry, the batch and the call report what they report with no cancel. The entries, the nodes
/// below each moved node and the nodes below each directory whose move the call stages bound the
/// time from the cancel to `LORE_EVENT_COMPLETE`, so a large batch can take longer than the 10
/// seconds `lore_shutdown` waits for calls. The handle stays usable, and apart from content its
/// reads fetch from the remote into the local store, the call changes nothing on disk.
///
/// A move keeps the node: its node id, its `file_id` and its children come along, and
/// the change is recorded as a move rather than as a deletion and an addition, so the
/// revision graph carries the node's history across it. The node reports
/// `LORE_NODE_STAGED_ACTION_MOVE` until the commit that freezes the tree, and so does
/// every node under a moved directory — their records do not change, but their paths do.
/// Two exceptions: a node added through this handle stays staged as an addition wherever
/// it lands, since it is in no revision a move could be recorded against; and a node
/// under the moved directory that is staged for deletion keeps its deletion, since it is
/// leaving the revision at the commit either way.
///
/// Both batch-level rules read the tree the whole batch produces rather than the one in
/// front of them. A destination inside the moved node's own subtree is rejected, and so
/// is one that lands there once the batch is applied — moving A under B and B under A is
/// a loop neither entry shows on its own. A name a live child of the destination already
/// holds is rejected, but a name the batch itself vacates is not: moving `x` out of a
/// directory while moving another node to `x` in it succeeds, and two entries taking one
/// name under one destination reject even though neither collides with the tree.
///
/// Entries apply one at a time, in batch order, because a move rewrites the parent and
/// sibling pointers of two child chains where `lore_revision_tree_add` only prepends to
/// one. A delete or move call waits for any other delete or move call on the same handle
/// to finish, so they apply one after the other, each checking its entries against the
/// tree the one before left.
///
/// | Terminal event                            | Payload                                          | Notes                                                       |
/// |-------------------------------------------|--------------------------------------------------|-------------------------------------------------------------|
/// | `LORE_EVENT_REVISION_TREE_MOVE_COMPLETE`  | `lore_revision_tree_move_complete_event_data_t`  | One per entry, carrying its `entry_id` and the moved node    |
/// | `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE` | `lore_revision_tree_batch_complete_event_data_t` | Exactly one, carrying the `batch_id` and the call's outcome  |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_move(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeMoveArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Move a batch of nodes in a loaded revision tree (async variant).
///
/// A cancel stops the call while it waits for a `lore_revision_tree_commit` on the handle to end,
/// while it waits for the handle's moves permit, which another move or a
/// `lore_revision_tree_delete` holds for its batch, an add holds while it restores a node, an add
/// or a `lore_revision_tree_link_add` while it adds its links, a `lore_revision_tree_modify` or a
/// `lore_revision_tree_link_update` while it moves pins, and an add, a link add, a modify or a link
/// update while it stages moves, and while it checks the entries. Stopped there, the call moves
/// nothing and reports each entry with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_REVISION_TREE_MOVE_COMPLETE`, and so do the batch and the call. Once its first entry
/// applies, the call takes no cancel: the apply runs to its end, moving the whole batch and staging
/// the moves of directories moved on the handle that its moves or another call's queued, and every
/// entry, the batch and the call report what they report with no cancel. The entries, the nodes
/// below each moved node and the nodes below each directory whose move the call stages bound the
/// time from the cancel to `LORE_EVENT_COMPLETE`, so a large batch can take longer than the 10
/// seconds `lore_shutdown` waits for calls. The handle stays usable, and apart from content its
/// reads fetch from the remote into the local store, the call changes nothing on disk.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_move_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeMoveArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionTreeMetadataSetArgs =
    crate::revision_tree::metadata_set::LoreRevisionTreeMetadataSetArgs;

/// Record a batch of `(key, value)` pairs on a loaded revision tree's in-progress
/// metadata.
///
/// A cancel stops the call only while it waits for a `lore_revision_tree_commit` on the handle to
/// end. The call then records nothing, reports each entry with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_REVISION_TREE_METADATA_SET_COMPLETE`, and reports `LORE_ERROR_CODE_CANCELLED` on
/// `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE` and `LORE_EVENT_COMPLETE`. Once it holds the handle,
/// the call records the whole batch, which a cancel does not stop, and reports its own status. The
/// handle stays usable, and the call changes nothing on disk.
///
/// `value` is a `lore_metadata_t`, which carries its own kind — set the union's
/// `tag` and the matching member. There is no separate format field and nothing
/// is parsed, so a value cannot be stored under a kind it is not, and a binary
/// value can hold any bytes rather than only text. This differs from
/// `lore_revision_metadata_set`, which takes text plus a parallel format array.
/// `lore_revision_tree_metadata_get` returns the same union.
///
/// Every entry is checked before any pair is recorded, so one bad entry rejects
/// the call and records nothing; the reason names the offending entry's batch
/// index, which a caller leaving `entry_id` at zero has no other way to
/// identify.
///
/// A repeated key is **not** rejected, unlike the duplicate-target rules on the
/// node verbs: entries apply in index order, so the last entry naming a key wins
/// — the same result as sending those pairs as separate calls.
///
/// Nothing reaches storage here. The pairs live on the handle until
/// `lore_revision_tree_commit` serializes them, so only this handle's
/// `lore_revision_tree_metadata_get` sees them. The whole batch applies under one
/// write lock, which is what makes it atomic and why there is no concurrency to
/// gain: the work is buffer writes, not I/O.
///
/// A revision's whole metadata is capped at 1 MiB. The cap counts the metadata
/// itself — keys, values and per-entry overhead — and not what a value refers
/// to: a value holding a content address costs the address, not the content
/// behind it.
///
/// A single entry larger than the whole cap is rejected here, since no amount of
/// removing other keys could make it fit. The running total is not checked here,
/// because what a revision ends up carrying is only known once every set has
/// run: a batch of individually legal entries that together push past the limit
/// is reported as recorded and fails later, at `lore_revision_tree_commit`.
///
/// | Terminal event                                    | Payload                                                 | Notes                                                       |
/// |---------------------------------------------------|---------------------------------------------------------|-------------------------------------------------------------|
/// | `LORE_EVENT_REVISION_TREE_METADATA_SET_COMPLETE`  | `lore_revision_tree_metadata_set_complete_event_data_t` | One per entry, carrying its `entry_id`                      |
/// | `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE`         | `lore_revision_tree_batch_complete_event_data_t`        | Exactly one, carrying the `batch_id` and the call's outcome  |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_metadata_set(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeMetadataSetArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Record a batch of metadata pairs on a loaded revision tree (async variant).
///
/// A cancel stops the call only while it waits for a `lore_revision_tree_commit` on the handle to
/// end. The call then records nothing, reports each entry with `LORE_ERROR_CODE_CANCELLED` on its
/// `LORE_EVENT_REVISION_TREE_METADATA_SET_COMPLETE`, and reports `LORE_ERROR_CODE_CANCELLED` on
/// `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE` and `LORE_EVENT_COMPLETE`. Once it holds the handle,
/// the call records the whole batch, which a cancel does not stop, and reports its own status. The
/// handle stays usable, and the call changes nothing on disk.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_metadata_set_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeMetadataSetArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionTreeMetadataGetArgs =
    crate::revision_tree::metadata_get::LoreRevisionTreeMetadataGetArgs;

/// Read a batch of metadata values from a loaded revision tree.
///
/// A cancel stops the call, with `include_revision` set, while it waits for a
/// `lore_revision_tree_commit` on the handle to end, and right before it reads the loaded
/// revision's metadata. Stopped there, the call reports each entry with `LORE_ERROR_CODE_CANCELLED`
/// on its `LORE_EVENT_REVISION_TREE_METADATA_GET_COMPLETE`, and reports `LORE_ERROR_CODE_CANCELLED`
/// on `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE` and `LORE_EVENT_COMPLETE`. Once that read has
/// started, the call runs to its end and reports its own status. The read, which can fetch from the
/// remote, bounds the time from the cancel to `LORE_EVENT_COMPLETE`. Without `include_revision`,
/// the call reads only the handle, and a cancel does not stop it. The handle stays usable, and a
/// cancel changes nothing a later call can observe.
///
/// By default this reads only the **revision being built** — what
/// `lore_revision_tree_metadata_set` recorded on this handle, which is exactly
/// what `lore_revision_tree_commit` will write. Nothing is inherited from the
/// revision the handle was loaded on. Set `include_revision` to `1` to also fall
/// back to that revision for a key the handle has no entry for; a pending entry
/// still wins, so the flag only adds answers.
///
/// A key present in neither emits **no event at all** and does not fail the call,
/// matching `lore_revision_metadata_get`: detect an absent key by tracking
/// whether a value event arrived for its `entry_id`. This verb is therefore **not
/// all-or-nothing**, unlike the other batch verbs — it mutates nothing, so one
/// unanswerable key costs the others nothing. Bad arguments still reject the
/// whole call.
///
/// A value comes back as the same `lore_metadata_t` that
/// `lore_revision_tree_metadata_set` takes, so it round-trips without either
/// side encoding it as text. Every kind is returned, raw binary included.
///
/// A value whose stored bytes do not match the kind they are tagged with, or
/// whose tag this build does not recognize, reports `LORE_ERROR_CODE_INTERNAL`
/// on that entry rather than staying silent, so it is never mistaken for an
/// absent key.
///
/// The revision's metadata is read once for the whole batch, which is what
/// batching buys here.
///
/// | Terminal event                                    | Payload                                                 | Notes                                                       |
/// |---------------------------------------------------|---------------------------------------------------------|-------------------------------------------------------------|
/// | `LORE_EVENT_REVISION_TREE_METADATA_GET_COMPLETE`  | `lore_revision_tree_metadata_get_complete_event_data_t` | One per key that resolved, carrying its `entry_id`; none for an absent key |
/// | `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE`         | `lore_revision_tree_batch_complete_event_data_t`        | Exactly one, carrying the `batch_id` and the call's outcome  |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_metadata_get(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeMetadataGetArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Read a batch of metadata values from a loaded revision tree (async variant).
///
/// A cancel stops the call, with `include_revision` set, while it waits for a
/// `lore_revision_tree_commit` on the handle to end, and right before it reads the loaded
/// revision's metadata. Stopped there, the call reports each entry with `LORE_ERROR_CODE_CANCELLED`
/// on its `LORE_EVENT_REVISION_TREE_METADATA_GET_COMPLETE`, and reports `LORE_ERROR_CODE_CANCELLED`
/// on `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE` and `LORE_EVENT_COMPLETE`. Once that read has
/// started, the call runs to its end and reports its own status. The read, which can fetch from the
/// remote, bounds the time from the cancel to `LORE_EVENT_COMPLETE`. Without `include_revision`,
/// the call reads only the handle, and a cancel does not stop it. The handle stays usable, and a
/// cancel changes nothing a later call can observe.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_metadata_get_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeMetadataGetArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionTreeMetadataClearArgs =
    crate::revision_tree::metadata_clear::LoreRevisionTreeMetadataClearArgs;

/// Remove a batch of keys from a loaded revision tree's in-progress metadata.
/// Every entry is checked before any key is removed, so one bad entry rejects the
/// call and removes nothing; the reason names the offending entry's batch index,
/// which a caller leaving `entry_id` at zero has no other way to identify.
///
/// A cancel stops the call only while it waits for a `lore_revision_tree_commit` on the handle to
/// end. The call then removes nothing, reports each entry with `LORE_ERROR_CODE_CANCELLED` and
/// `removed = 0` on its `LORE_EVENT_REVISION_TREE_METADATA_CLEAR_COMPLETE`, and reports
/// `LORE_ERROR_CODE_CANCELLED` on `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE` and
/// `LORE_EVENT_COMPLETE`. Once it holds the handle, the call removes the whole batch, which a
/// cancel does not stop, and reports its own status. The handle stays usable, and the call changes
/// nothing on disk.
///
/// **Clearing a key that is not set is a no-op success**, not a failure. The
/// terminal's `removed` field says which happened: `1` when the key was there and
/// is now gone, `0` when there was nothing to remove. A repeated key is likewise
/// not rejected — the second entry naming it reports `removed = 0`.
///
/// This clears the **pending** metadata that `lore_revision_tree_metadata_set`
/// records and `lore_revision_tree_metadata_get` reads first; a key frozen in the
/// loaded revision is not reachable from here, since clearing edits the revision
/// being built and the one it was loaded from is immutable. The whole batch
/// applies under one write lock, which is what makes it atomic.
///
/// | Terminal event                                      | Payload                                                   | Notes                                                       |
/// |-----------------------------------------------------|-----------------------------------------------------------|-------------------------------------------------------------|
/// | `LORE_EVENT_REVISION_TREE_METADATA_CLEAR_COMPLETE`  | `lore_revision_tree_metadata_clear_complete_event_data_t` | One per entry, carrying its `entry_id` and `removed`        |
/// | `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE`           | `lore_revision_tree_batch_complete_event_data_t`          | Exactly one, carrying the `batch_id` and the call's outcome  |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_metadata_clear(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeMetadataClearArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Remove a batch of metadata keys from a loaded revision tree (async variant).
///
/// A cancel stops the call only while it waits for a `lore_revision_tree_commit` on the handle to
/// end. The call then removes nothing, reports each entry with `LORE_ERROR_CODE_CANCELLED` and
/// `removed = 0` on its `LORE_EVENT_REVISION_TREE_METADATA_CLEAR_COMPLETE`, and reports
/// `LORE_ERROR_CODE_CANCELLED` on `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE` and
/// `LORE_EVENT_COMPLETE`. Once it holds the handle, the call removes the whole batch, which a
/// cancel does not stop, and reports its own status. The handle stays usable, and the call changes
/// nothing on disk.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_metadata_clear_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeMetadataClearArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionTreeCommitArgs = crate::revision_tree::commit::LoreRevisionTreeCommitArgs;
pub type LoreRevisionTreeCommitOptions =
    crate::revision_tree::commit::LoreRevisionTreeCommitOptions;

/// Freeze a loaded revision tree into a new revision and advance its branch tip.
///
/// A cancel stops the call while it waits for another call on the handle to end, while it reads
/// the branch from the remote, while it checks the staged tree, and right before it starts to free
/// and write. Stopped there, the call commits nothing and reports `LORE_ERROR_CODE_CANCELLED` on
/// `LORE_EVENT_REVISION_TREE_COMMIT_COMPLETE` and `LORE_EVENT_COMPLETE`. The tree, the handle and
/// its pending metadata stay as they were, but for the upload choice the call resolved once it
/// held the handle, which stays on the handle as after a rejected commit. Apart from the content
/// its reads fetch from the remote into the local store and the branch metadata record its branch
/// lookup keeps locally, the call changes nothing on disk. Once it starts to free and write, the
/// call takes no cancel: it commits, or fails as it does with no cancel, and reports its own
/// status. The staged changes, the added subtrees `lore_revision_tree_delete` removed, and the
/// blocks they change, written twice, the first time to the local store only, bound the time from
/// the cancel to `LORE_EVENT_COMPLETE`. With `options.parent_other` set, where the tree or that
/// revision changed a file that the other holds at neither its path nor its node id, or doesn't
/// hold, the call also compares the tree with that revision once to record the file's history,
/// which bounds that time too. The handle stays usable.
///
/// **The branch is not an argument.** It is the revision's own, read from the
/// `branch` metadata key: set it with `lore_revision_tree_metadata_set` to start a
/// branch's history, and leave it unset to continue the loaded revision's branch. A
/// key that is set must name either the loaded revision's branch or a branch whose
/// branch point is exactly the loaded revision. A handle loaded from the zero
/// revision has no parent to read a branch from and must set the key.
///
/// The revision records exactly the metadata set on the handle — nothing is
/// inherited from the revision it was loaded on — plus the three facts about the
/// commit the caller did not supply: the branch, the timestamp if unset, and
/// `created-by` / `committed-by` if unset. The commit message is caller metadata like
/// any other: set `"message"` before committing.
///
/// On success the handle stays usable and now *is* the new revision: node ids
/// captured before the commit still resolve, and further edits commit on top. The
/// pending metadata is emptied, so the next revision starts fresh.
///
/// **A commit is all-or-nothing against the handle.** Either it succeeds and the
/// handle is consistent on the new revision, or it fails and the handle is
/// consistent on the state it had before the call. A call rejected by its checks —
/// nothing staged, an unusable branch, a tree the validator refuses, or a branch tip
/// that has already moved — writes nothing but the content its reads fetch from the
/// remote into the local store and the branch metadata record its branch lookup keeps
/// locally. A failure once the freeze has begun leaves a part-frozen tree, which is
/// discarded and rebuilt from a snapshot taken before the freeze started, so the handle
/// comes back on the revision it was on with the edits still staged. Either way
/// recovery is to fix what the terminal reported and retry **on the same handle**: no
/// close, no reload, no re-applying edits. The one failure that still poisons the
/// handle is a restore that itself fails, which reports `INTERNAL` saying so. When the
/// branch had advanced, `new_tip_hash` on the terminal carries that tip, which is also
/// how a caller tells that failure apart: the call's error set holds neither
/// `BRANCH_ADVANCED` nor `NOTHING_STAGED`, which the file-system commit reports, so a
/// tip collision and an empty commit both report `INTERNAL` with the reason in the
/// completion detail.
///
/// A `branch` key naming a branch that doesn't exist, on a handle loaded from a revision, reports
/// `LORE_ERROR_CODE_BRANCH_NOT_FOUND`. A refusal or an unavailable remote reports its code:
/// `LORE_ERROR_CODE_NOT_AUTHENTICATED`, `LORE_ERROR_CODE_NOT_AUTHORIZED`,
/// `LORE_ERROR_CODE_SLOW_DOWN`, `LORE_ERROR_CODE_DISCONNECTED`, `LORE_ERROR_CODE_NOT_CONNECTED` or
/// `LORE_ERROR_CODE_MAINTENANCE`. Any other failure that isn't a caller mistake or a cancel reports
/// `LORE_ERROR_CODE_INTERNAL` with the reason in the completion detail.
///
/// **A merge revision.** `options.parent_other` names a second parent, the merged
/// revision; zero commits a revision with one parent. The loaded revision is always the
/// first parent: load the handle at the revision the branch continues, apply the result of
/// merging as edits, and name the merged revision. The revision is numbered one above the
/// higher of its parents' numbers, every change it records is marked as merged, and it
/// commits even with no edits and no metadata set. A second parent that is the loaded
/// revision, that the handle's store doesn't hold, or that is given to a handle loaded from
/// the zero revision, is refused with `LORE_ERROR_CODE_INVALID_ARGUMENTS` before anything is
/// written, naming its hash; another failure to read it reports as the call's other reads do.
/// A second parent claims that the revision holds that revision's history: name one only where
/// merging brought in the whole of the merged line.
///
/// `options.remote_write = 1` uploads within the call. It is a request, not a
/// guarantee: a store bound offline or local-only, or a call passing
/// `globals.local`, silently commits local-only. So does a store opened without a
/// remote configuration — there is nothing to upload to, and the commit still
/// reports success. Per-call flags contradicting the store's bound flags reject the
/// call.
///
/// **The commit holds the handle for the length of the call.** No other call on the
/// same handle runs while the tree is frozen, so an edit issued concurrently lands
/// wholly before the commit reads the tree or wholly after it finishes, two commits
/// on one handle serialize, and `metadata_set` can no longer lose an edit to the
/// commit. A commit on a large tree therefore blocks reads on that handle for its
/// duration, and a callback that re-enters the API on the same handle deadlocks —
/// which the callback contract already forbids. Commits from *different* handles or
/// processes still race, and the branch tip compare-and-swap decides them.
///
/// `remote_write` is resolved onto the handle's shared repository context, so the
/// value outlives the call: the handle carries whatever the last commit resolved.
///
/// | Terminal event                                | Payload                                             | Notes                                                             |
/// |-----------------------------------------------|-----------------------------------------------------|-------------------------------------------------------------------|
/// | `LORE_EVENT_REVISION_TREE_COMMIT_COMPLETE`    | `lore_revision_tree_commit_complete_event_data_t`   | Exactly one; carries the new revision, or the new tip on collision |
/// | `LORE_EVENT_REVISION_COMMIT_REVISION`         | `lore_revision_commit_revision_event_data_t`        | On success, for continuity with file-system commit consumers       |
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_commit(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeCommitArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Freeze a loaded revision tree into a new revision (async variant).
///
/// A cancel stops the call while it waits for another call on the handle to end, while it reads
/// the branch from the remote, while it checks the staged tree, and right before it starts to free
/// and write. Stopped there, the call commits nothing and reports `LORE_ERROR_CODE_CANCELLED` on
/// `LORE_EVENT_REVISION_TREE_COMMIT_COMPLETE` and `LORE_EVENT_COMPLETE`. The tree, the handle and
/// its pending metadata stay as they were, but for the upload choice the call resolved once it
/// held the handle, which stays on the handle as after a rejected commit. Apart from the content
/// its reads fetch from the remote into the local store and the branch metadata record its branch
/// lookup keeps locally, the call changes nothing on disk. Once it starts to free and write, the
/// call takes no cancel: it commits, or fails as it does with no cancel, and reports its own
/// status. The staged changes, the added subtrees `lore_revision_tree_delete` removed, and the
/// blocks they change, written twice, the first time to the local store only, bound the time from
/// the cancel to `LORE_EVENT_COMPLETE`. With `options.parent_other` set, where the tree or that
/// revision changed a file that the other holds at neither its path nor its node id, or doesn't
/// hold, the call also compares the tree with that revision once to record the file's history,
/// which bounds that time too. The handle stays usable.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_tree_commit_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionTreeCommitArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionIdentifier = crate::revision_graph::LoreRevisionIdentifier;
pub type LoreRevisionGraphRevisionResolveArgs =
    crate::revision_graph::revision_resolve::LoreRevisionGraphRevisionResolveArgs;

/// Resolve `args->revision` to a revision at each location the call consults.
///
/// This call does not take a cancel yet.
///
/// The call consults the remote of `args->store`, if it has one, then the local store: the local
/// store alone where `local` or `offline` is set in `globals` or was set when `args->store` was
/// opened, and the remote alone where `remote` is. A block the local store doesn't hold counts as
/// absent there. At the remote, the call stores the revision state and metadata it reads in the
/// local store, and for a revision number, every revision state on the page of the remote's
/// revision list that holds it. It reads the latest revision's state and the metadata from the
/// local store where it holds them, and the state a hash names from the remote alone, so a hash
/// the local store holds and the remote lacks is absent at the remote. The local store, consulted
/// after the remote, then holds the state of a hash the remote resolved. It ignores `globals.force`
/// and `globals.dry_run`, and `lore_storage_close` waits for it.
///
/// The call sends a `LORE_EVENT_REVISION_GRAPH_REVISION` for each location that holds the revision.
/// A revision number can name a different revision at each location, where the local latest holds
/// revisions the remote lacks. Each location the call consults ends with its
/// `LORE_EVENT_REVISION_GRAPH_LOCATION_COMPLETE`, which carries no error and no records where the
/// location doesn't hold the revision. A failure at a location fails the call with that location's
/// error, the remote's where both fail, once the call has consulted the other location too.
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_GRAPH_REVISION` | `lore_revision_graph_revision_event_data_t` | The revision, as one location resolves it |
/// | `LORE_EVENT_REVISION_GRAPH_LOCATION_COMPLETE` | `lore_revision_graph_location_complete_event_data_t` | One location's outcome, after its record, if any |
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | A log line |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status` is `0` on success or the error code, with its detail in `error` |
///
/// Fails with:
/// - error code 3 (invalid arguments) for a malformed `args->revision`, an unknown or closed
///   `args->store`, and location flags that contradict each other or those `args->store` was
///   opened with;
/// - error code 111 (no remote) where `remote` is set in `globals` and `args->store` has no remote;
/// - error code 88 (revision not found) where no location consulted holds the revision, and
///   error code 87 (branch not found) in its place where none holds `args->revision.branch`;
/// - error code 118 (oversized) where a location holds a revision metadata blob over 1 MiB;
/// - error code 16 (not authenticated) where the call has no login or tokens the remote accepts.
///   The call starts no login: the caller logs in, with `lore_auth_login_interactive` or
///   `lore_auth_login_with_token`, and calls again, and a storage handle's open connection picks
///   up the new login within a minute. A caller that passes its own tokens in `globals` opens a
///   new storage handle with fresh ones, since an open connection keeps the tokens it connected
///   with;
/// - error codes 17 (not authorized), 28 (disconnected), 29 (not connected), 30 (maintenance) and
///   31 (slow down) where the remote refuses the call or can't be reached;
/// - error code -1 (internal) for any other failure, such as a corrupt block.
///
/// An event's strings, arrays and error detail are valid only during the callback invocation that
/// delivers it. This call and `lore_revision_graph_revision_resolve_async` copy `args` before they
/// return, so an `_async` caller can free `args` and its strings once the call returns. A caller
/// that passes the same `globals.correlation_id` on every call over one storage handle reuses one
/// storage session per connection, as with the `lore_storage_*` calls. `args->id`, which every
/// `LORE_EVENT_REVISION_GRAPH_*` event echoes, is separate from it.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_graph_revision_resolve(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionGraphRevisionResolveArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Resolve a revision identifier at each location the call consults (async variant).
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_graph_revision_resolve_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionGraphRevisionResolveArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionGraphBranchResolveArgs =
    crate::revision_graph::branch_resolve::LoreRevisionGraphBranchResolveArgs;

/// Resolve `args->name` to the branch it names at each location the call consults.
///
/// This call does not take a cancel yet.
///
/// An archived branch's name no longer names it, so the call doesn't resolve an archived branch,
/// except, in the local store, one an older version of Lore archived whose id derives from its
/// name. The call consults the locations, works at each, and fails as
/// `lore_revision_graph_revision_resolve` describes. It sends a `LORE_EVENT_REVISION_GRAPH_BRANCH`
/// for each location where the name names a branch. The local store's record is followed by a
/// `LORE_EVENT_REVISION_GRAPH_INSTANCE` for each repository instance registered in the local store
/// whose current branch it is, stale ones included; the call retires no registration, and leaves
/// out each instance whose registration the local store can't read, which a `LORE_EVENT_LOG`
/// warning counts. Each location the call consults ends with its
/// `LORE_EVENT_REVISION_GRAPH_LOCATION_COMPLETE`, whose `records` counts the instance records too.
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_GRAPH_BRANCH` | `lore_revision_graph_branch_event_data_t` | The branch, as one location holds it |
/// | `LORE_EVENT_REVISION_GRAPH_INSTANCE` | `lore_revision_graph_instance_event_data_t` | An instance on the branch, after the local store's branch record |
/// | `LORE_EVENT_REVISION_GRAPH_LOCATION_COMPLETE` | `lore_revision_graph_location_complete_event_data_t` | One location's outcome, after its records |
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | A log line |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status` is `0` on success or the error code, with its detail in `error` |
///
/// Fails with:
/// - error code 3 (invalid arguments) for a name that is empty, longer than 1000 bytes, not UTF-8
///   or reads as a branch id, an unknown or closed `args->store`, and location flags that
///   contradict each other or those `args->store` was opened with;
/// - error code 111 (no remote) where `remote` is set in `globals` and `args->store` has no remote;
/// - error code 87 (branch not found) where the name names no branch at any location consulted;
/// - error code 80 (address not found) where the remote lacks the metadata blob it names for the
///   branch, whose address the error detail names;
/// - error code 118 (oversized) where a location holds a metadata blob larger than 1 MiB;
/// - error code 16 (not authenticated) where the call has no login or tokens the remote accepts.
///   The call starts no login: the caller logs in, with `lore_auth_login_interactive` or
///   `lore_auth_login_with_token`, and calls again, and a storage handle's open connection picks
///   up the new login within a minute. A caller that passes its own tokens in `globals` opens a
///   new storage handle with fresh ones, since an open connection keeps the tokens it connected
///   with;
/// - error codes 17 (not authorized), 28 (disconnected), 29 (not connected), 30 (maintenance) and
///   31 (slow down) where the remote refuses the call or can't be reached;
/// - error code -1 (internal) for any other failure, such as a corrupt block.
///
/// An event's strings, arrays and error detail are valid only during the callback invocation that
/// delivers it. This call and `lore_revision_graph_branch_resolve_async` copy `args` before they
/// return, so an `_async` caller can free `args` and its strings once the call returns. A caller
/// that passes the same `globals.correlation_id` on every call over one storage handle reuses one
/// storage session per connection, as with the `lore_storage_*` calls. `args->id`, which every
/// `LORE_EVENT_REVISION_GRAPH_*` event echoes, is separate from it.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_graph_branch_resolve(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionGraphBranchResolveArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Resolve a branch name at each location the call consults (async variant).
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_graph_branch_resolve_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionGraphBranchResolveArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionGraphBranchListArgs =
    crate::revision_graph::branch_list::LoreRevisionGraphBranchListArgs;

/// List the branches of `args->repository` at each location the call consults.
///
/// This call does not take a cancel yet.
///
/// The call consults the locations, works at each, and fails as
/// `lore_revision_graph_revision_resolve` describes. It sends a `LORE_EVENT_REVISION_GRAPH_BRANCH`
/// for each branch at each location, in no particular order. Each of the local store's branch
/// records is followed by the instance records `lore_revision_graph_branch_resolve` sends for that
/// branch. Each location the call consults ends with its
/// `LORE_EVENT_REVISION_GRAPH_LOCATION_COMPLETE`, whose `records` counts the branch and instance
/// records. With `args->include_archived` set, a branch whose create, name lookup or clone has
/// stored its metadata and not yet claimed its name can list as archived, and one whose lookup or
/// clone then finds its name held by another branch keeps listing as archived. In the local store,
/// a live branch whose id an older version of Lore derived from its name, and that no name maps to,
/// lists only with `args->include_archived` set, and as archived; a branch whose metadata key or
/// metadata blob the local store lacks doesn't list there.
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_GRAPH_BRANCH` | `lore_revision_graph_branch_event_data_t` | A branch, as one location holds it |
/// | `LORE_EVENT_REVISION_GRAPH_INSTANCE` | `lore_revision_graph_instance_event_data_t` | An instance on the branch of the local branch record it follows |
/// | `LORE_EVENT_REVISION_GRAPH_LOCATION_COMPLETE` | `lore_revision_graph_location_complete_event_data_t` | One location's outcome, after its records |
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | A log line |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status` is `0` on success or the error code, with its detail in `error` |
///
/// Fails with:
/// - error code 3 (invalid arguments) for a creator that is not UTF-8, an unknown or closed
///   `args->store`, and location flags that contradict each other or those `args->store` was
///   opened with;
/// - error code 111 (no remote) where `remote` is set in `globals` and `args->store` has no remote;
/// - error code 80 (address not found) where the remote lacks the metadata blob it names for a
///   branch, whose address the error detail names;
/// - error code 118 (oversized) where a location holds a metadata blob larger than 1 MiB;
/// - error code 16 (not authenticated) where the call has no login or tokens the remote accepts.
///   The call starts no login: the caller logs in, with `lore_auth_login_interactive` or
///   `lore_auth_login_with_token`, and calls again, and a storage handle's open connection picks
///   up the new login within a minute. A caller that passes its own tokens in `globals` opens a
///   new storage handle with fresh ones, since an open connection keeps the tokens it connected
///   with;
/// - error codes 17 (not authorized), 28 (disconnected), 29 (not connected), 30 (maintenance) and
///   31 (slow down) where the remote refuses the call or can't be reached;
/// - error code -1 (internal) for any other failure, such as a corrupt block.
///
/// An event's strings, arrays and error detail are valid only during the callback invocation that
/// delivers it. This call and `lore_revision_graph_branch_list_async` copy `args` before they
/// return, so an `_async` caller can free `args` and its strings once the call returns. A caller
/// that passes the same `globals.correlation_id` on every call over one storage handle reuses one
/// storage session per connection, as with the `lore_storage_*` calls. `args->id`, which every
/// `LORE_EVENT_REVISION_GRAPH_*` event echoes, is separate from it.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_graph_branch_list(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionGraphBranchListArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// List the branches of a repository at each location the call consults (async variant).
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_graph_branch_list_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionGraphBranchListArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionGraphBranchMetadataGetArgs =
    crate::revision_graph::branch_metadata_get::LoreRevisionGraphBranchMetadataGetArgs;

/// Read the metadata of `args->branch` at each location the call consults.
///
/// This call does not take a cancel yet.
///
/// The call consults the locations, works at each, and fails as
/// `lore_revision_graph_revision_resolve` describes. It sends a
/// `LORE_EVENT_REVISION_GRAPH_BRANCH_METADATA` for each entry of the branch's metadata at each
/// location that holds the branch, built-in entries included, in the order the location stores
/// them, or only for the entry `args->key` names where `args->key` isn't empty. A location without
/// metadata for the branch doesn't hold it, and in the local store a metadata blob the store lacks
/// counts as none. Lore Server answers a failed read of the branch's metadata key as a missing key,
/// which reads as a remote that doesn't hold the branch. An archived branch reads like a live one.
/// A `protect` entry is reported with the type it's stored with: Lore and Lore Server read a
/// one-byte value of any type by its byte, and any other value as unprotected. The `archived` and
/// `restored` entries alone don't say whether the branch is archived, since a restore keeps
/// `archived` beside `restored` and an older version's archive wrote no `archived` entry;
/// `lore_revision_graph_branch_list` with `include_archived` set says whether it is. An entry whose
/// key isn't UTF-8, whose type this build doesn't define, or whose value doesn't decode as its type
/// is left out, with one `LORE_EVENT_LOG` warning from each location that leaves any out. Each
/// location the call consults ends with its
/// `LORE_EVENT_REVISION_GRAPH_LOCATION_COMPLETE`, which carries no error and no records where the
/// location doesn't hold the branch, or, for a non-empty `args->key`, holds it without that key.
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_GRAPH_BRANCH_METADATA` | `lore_revision_graph_branch_metadata_event_data_t` | One entry of the branch's metadata, as one location holds it |
/// | `LORE_EVENT_REVISION_GRAPH_LOCATION_COMPLETE` | `lore_revision_graph_location_complete_event_data_t` | One location's outcome, after its records |
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | A log line |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status` is `0` on success or the error code, with its detail in `error` |
///
/// Fails with:
/// - error code 3 (invalid arguments) for a zero `args->branch`, an `args->key` that is not UTF-8,
///   an unknown or closed `args->store`, and location flags that contradict each other or those
///   `args->store` was opened with;
/// - error code 111 (no remote) where `remote` is set in `globals` and `args->store` has no remote;
/// - error code 87 (branch not found) where no location consulted holds the branch;
/// - error code 80 (address not found) where the remote lacks the metadata blob it names for the
///   branch, whose address the error detail names;
/// - error code 118 (oversized) where a location holds a metadata blob larger than 1 MiB;
/// - error code 16 (not authenticated) where the call has no login or tokens the remote accepts.
///   The call starts no login: the caller logs in, with `lore_auth_login_interactive` or
///   `lore_auth_login_with_token`, and calls again, and a storage handle's open connection picks
///   up the new login within a minute. A caller that passes its own tokens in `globals` opens a
///   new storage handle with fresh ones, since an open connection keeps the tokens it connected
///   with;
/// - error codes 17 (not authorized), 28 (disconnected), 29 (not connected), 30 (maintenance) and
///   31 (slow down) where the remote refuses the call or can't be reached;
/// - error code -1 (internal) for any other failure, such as a corrupt block.
///
/// An event's strings, binary values, arrays and error detail are valid only during the callback
/// invocation that delivers it. This call and `lore_revision_graph_branch_metadata_get_async` copy
/// `args` before they return, so an `_async` caller can free `args` and its strings once the call
/// returns. A caller that passes the same `globals.correlation_id` on every call over one storage
/// handle reuses one storage session per connection, as with the `lore_storage_*` calls.
/// `args->id`, which every `LORE_EVENT_REVISION_GRAPH_*` event echoes, is separate from it.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_graph_branch_metadata_get(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionGraphBranchMetadataGetArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Read the metadata of a branch at each location the call consults (async variant).
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_graph_branch_metadata_get_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionGraphBranchMetadataGetArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionGraphBranchMetadataEntry =
    crate::revision_graph::branch_metadata_set::LoreRevisionGraphBranchMetadataEntry;
pub type LoreRevisionGraphBranchMetadataSetArgs =
    crate::revision_graph::branch_metadata_set::LoreRevisionGraphBranchMetadataSetArgs;

/// Edit the metadata of `args->branch` at each location the call consults: set each of
/// `args->entries`, replacing the value its key holds, and remove each key of `args->remove`.
///
/// This call does not take a cancel yet.
///
/// The call consults the locations `lore_revision_graph_revision_resolve` describes, the remote
/// first, and checks its arguments before it reads either. Neither list may name a read-only key:
/// `id`, `name`, `category`, `creator`, `created`, `stack`, `parent`, `branch-point`, `archived`,
/// `restored`, `restoring`, `released` or `scope`. `protect` can be set, with a
/// `LORE_METADATA_TYPE_BOOLEAN` value, but not removed. Each value's `tag` must be a
/// `LORE_METADATA_TYPE_*` value; any other is undefined behavior, which no error code reports. The
/// call ignores `globals.force` and `globals.dry_run`, and `lore_storage_close` waits for it.
///
/// At each location, the call reads the metadata as `lore_revision_graph_branch_metadata_get`
/// does and applies the edits to it. Where they change it, the call checks its address values,
/// writes it, and swaps it in for the metadata it read. Where another writer swapped first, the
/// call applies the edits to that writer's metadata and swaps again, at most eight swaps at one
/// location, so the last writer wins, key by key. Where the edits leave the metadata as it was,
/// the call checks and writes nothing there. The call edits no location that doesn't hold the
/// branch, or whose metadata another writer removed.
///
/// At the remote, the check covers every address value of the new metadata, and in the local
/// store the addresses `args->entries` sets, whose payloads the local store must hold. An address
/// with a zero hash needs no check. The call sends no address payload: the caller puts it at the
/// remote first, with `lore_storage_put` and an item with `remote_write` set. The call writes the
/// new metadata at the remote through the local store of `args->store`, which it queries and where
/// it records each fragment it stores, adding a payload only for a fragment list or a fragment
/// whose upload failed. Its other work at one location never reads or writes the other.
///
/// Each location that holds the branch then sends a `LORE_EVENT_REVISION_GRAPH_BRANCH_METADATA`
/// for each entry of the metadata it holds after the call, other writers' entries included, and
/// leaves entries out as `lore_revision_graph_branch_metadata_get` does. Each location the call
/// consults ends with its `LORE_EVENT_REVISION_GRAPH_LOCATION_COMPLETE`, which carries no error and
/// no records where the location doesn't hold the branch. A failure at the remote fails the call
/// before it reaches the local store, so no complete event for the local store follows. A call that
/// fails in the local store after the remote succeeded can be retried with `local` set. Since a
/// failed read of the metadata key at the remote reads as a miss there, a caller that needs both
/// locations edited checks that each location's complete event reports records.
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_GRAPH_BRANCH_METADATA` | `lore_revision_graph_branch_metadata_event_data_t` | One entry of the branch's metadata, as one location holds it after the call |
/// | `LORE_EVENT_REVISION_GRAPH_LOCATION_COMPLETE` | `lore_revision_graph_location_complete_event_data_t` | One location's outcome, after its records |
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | A log line |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status` is `0` on success or the error code, with its detail in `error` |
///
/// Fails with:
/// - error code 3 (invalid arguments) for a zero `args->branch`; an empty or read-only key, or a
///   key the two lists name more than once between them; `protect` in `args->remove` or with a
///   value that isn't Boolean; a key or a `LORE_METADATA_TYPE_STRING` value that is not UTF-8; an
///   unknown or closed `args->store`; and location flags that contradict each other or those
///   `args->store` was opened with;
/// - error code 111 (no remote) where `remote` is set in `globals` and `args->store` has no remote;
/// - error code 87 (branch not found) where no location consulted holds the branch;
/// - error code 118 (oversized) where the edited metadata is larger than 1 MiB, or a location holds
///   a metadata blob larger than that;
/// - error code 80 (address not found) where an address value the call checks names a payload the
///   location doesn't hold, or the remote lacks a metadata blob it names for the branch. The error
///   detail names the address;
/// - error code 41 (branch advanced) where another writer changed the metadata at a location before
///   each of the call's eight swaps there. The error's message speaks of a branch's latest, while
///   its trace names the metadata swap;
/// - error code 16 (not authenticated) where the call has no login or tokens the remote accepts.
///   The call starts no login: the caller logs in, with `lore_auth_login_interactive` or
///   `lore_auth_login_with_token`, and calls again, and a storage handle's open connection picks
///   up the new login within a minute. A caller that passes its own tokens in `globals` opens a
///   new storage handle with fresh ones, since an open connection keeps the tokens it connected
///   with;
/// - error code 17 (not authorized) where the remote refuses the call, among them a change to
///   `protect` without repository administration, and error codes 28 (disconnected), 29 (not
///   connected), 30 (maintenance) and 31 (slow down) where the remote can't be reached;
/// - error code -1 (internal) for any other failure, such as a corrupt block, or new metadata whose
///   upload failed and that the remote then can't read.
///
/// An event's strings, binary values, arrays and error detail are valid only during the callback
/// invocation that delivers it. This call and `lore_revision_graph_branch_metadata_set_async` copy
/// `args` before they return, so an `_async` caller can free `args`, its arrays, strings and binary
/// values once the call returns. A caller that passes the same `globals.correlation_id` on every
/// call over one storage handle reuses one storage session per connection, as with the
/// `lore_storage_*` calls. `args->id`, which every `LORE_EVENT_REVISION_GRAPH_*` event echoes, is
/// separate from it.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_graph_branch_metadata_set(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionGraphBranchMetadataSetArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Edit the metadata of a branch at each location the call consults (async variant).
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_graph_branch_metadata_set_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionGraphBranchMetadataSetArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionGraphBranchCreateArgs =
    crate::revision_graph::branch_create::LoreRevisionGraphBranchCreateArgs;

/// Create a branch named `args->name` in `args->category`, starting at the revision `args->from`
/// names, at each location the call consults.
///
/// This call does not take a cancel yet.
///
/// With no location flag, the call creates the branch at the remote, if `args->store` has one, and
/// in the local store; `local` or `offline` creates it in the local store alone, and `remote` at
/// the remote alone. The call checks the name, the category and the creator before it reads either
/// location. Before it creates anything, it reads at each location it creates on where the branch
/// starts, and whether a live branch holds the name there, compared regardless of case; at the
/// remote, it also reads whether a non-zero `args->scope` names a live scope. A hash in
/// `args->from` makes the revision's own branch the parent, as any location consulted records it,
/// and a branch makes that branch the parent, at its latest or at the revision number given. The
/// branch point must be the same revision at every location the call creates on. The new branch's
/// stack is that branch point, then the parent's stack, from the local store's metadata of the
/// parent or, where the local store lacks it, from the remote's.
///
/// The call creates the branch with a new id at the remote first, then in the local store under the
/// same id, name, category, creator and stack. Each location records its own `created` time. The
/// creator is the call's user id, else `globals.identity`, else the identity `args->store` was
/// opened with, else the identity the remote connection authenticated as; the local store records
/// the creator the remote returns. The remote creates the branch in the scope `args->scope` names,
/// and where it is zero has the branch inherit its scope. The local store records the scope
/// `args->scope` names, the default scope included, or else the scope the remote assigns the
/// branch, which the remote returns for any scope but the default. A branch created at both
/// locations starts with its local latest in sync with the remote, and one created in the local
/// store alone starts divergent. A name an archived branch held gets a new branch with a new id;
/// the archived branch keeps its own. The call ignores `globals.force` and `globals.dry_run`, and
/// `lore_storage_close` waits for it.
///
/// Each location the call creates the branch on sends a `LORE_EVENT_REVISION_GRAPH_BRANCH` with
/// the branch's record, then its `LORE_EVENT_REVISION_GRAPH_LOCATION_COMPLETE`. A refusal found
/// before the call creates anything, such as a name a live branch holds, fails the call with no
/// location complete event. A failed read at a location, a refused connection included, ends that
/// location with its complete event, which carries the error, and fails the call. A failure at the
/// remote fails the call before it reaches the local store, so no complete event for the local
/// store follows. To commit on the new branch, load a tree at its latest with
/// `lore_revision_tree_load`, set the `branch` metadata key to the record's `branch` as a
/// `LORE_METADATA_TYPE_CONTEXT` value, and commit.
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_GRAPH_BRANCH` | `lore_revision_graph_branch_event_data_t` | The new branch, as one location records it |
/// | `LORE_EVENT_REVISION_GRAPH_LOCATION_COMPLETE` | `lore_revision_graph_location_complete_event_data_t` | One location's outcome, after its record |
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | A log line |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status` is `0` on success or the error code, with its detail in `error` |
///
/// Fails with:
/// - error code 3 (invalid arguments) for a name that is empty, longer than 1000 bytes, not UTF-8
///   or reads as a branch id; a category or a creator longer than 1000 bytes; a malformed
///   `args->from`; a parent in the personal category; a parent without a latest revision that isn't
///   the repository's default branch, or, with the local store alone, whose store holds no
///   repository metadata to tell; an unknown or closed `args->store`; location flags that
///   contradict each other or those `args->store` was opened with; an `args->scope` the remote
///   doesn't hold, or holds archived; a non-zero `args->scope` where the call doesn't create the
///   branch at the remote; and a create the remote refuses with `FAILED_PRECONDITION`, whose
///   message the detail carries, such as the restore of a branch whose scope a purge removed or has
///   marked, or a refusal of a branch-create hook, other than one naming a blob the remote lacks,
///   which fails with error code 80;
/// - error code 111 (no remote) where `remote` is set in `globals` and `args->store` has no remote;
/// - error code 87 (branch not found) where no location consulted holds the parent, records the
///   own branch of the revision `args->from` names, or holds the parent's metadata;
/// - error code 88 (revision not found) where a location the call creates on lacks the revision
///   `args->from` names, its revision number, or the parent another location holds;
/// - error code 42 (divergent) where `args->from` resolves to different revisions at the locations
///   the call creates on;
/// - error code 57 (branch already exists) where a live branch holds the name at a location the
///   call creates on, as for the loser of two concurrent creates;
/// - error code 80 (address not found) where the remote lacks a blob it names, such as the
///   repository's metadata;
/// - error code 118 (oversized) where a location holds a metadata blob larger than 1 MiB;
/// - error code 16 (not authenticated) where the call has no login or tokens the remote accepts.
///   The call starts no login: the caller logs in, with `lore_auth_login_interactive` or
///   `lore_auth_login_with_token`, and calls again, and a storage handle's open connection picks
///   up the new login within a minute. A caller that passes its own tokens in `globals` opens a
///   new storage handle with fresh ones, since an open connection keeps the tokens it connected
///   with;
/// - error codes 17 (not authorized), 28 (disconnected), 29 (not connected), 30 (maintenance) and
///   31 (slow down) where the remote refuses the call or can't be reached;
/// - error code -1 (internal) for any other failure, such as a corrupt block, a refusal of the
///   create at the remote that the call can't attribute, whose message the detail carries, or a
///   remote that predates scopes where `args->scope` names one.
///
/// An event's strings, arrays and error detail are valid only during the callback invocation that
/// delivers it. This call and `lore_revision_graph_branch_create_async` copy `args` before they
/// return, so an `_async` caller can free `args` and its strings once the call returns. A caller
/// that passes the same `globals.correlation_id` on every call over one storage handle reuses one
/// storage session per connection, as with the `lore_storage_*` calls. `args->id`, which every
/// `LORE_EVENT_REVISION_GRAPH_*` event echoes, is separate from it.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_graph_branch_create(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionGraphBranchCreateArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Create a branch at each location the call consults (async variant).
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_graph_branch_create_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionGraphBranchCreateArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionGraphBranchArchiveArgs =
    crate::revision_graph::branch_archive::LoreRevisionGraphBranchArchiveArgs;

/// Archive `args->branch` at each location the call consults.
///
/// This call does not take a cancel yet.
///
/// With no location flag, the call archives the branch at the remote, if `args->store` has one,
/// and in the local store; `local` or `offline` archives it in the local store alone, and `remote`
/// at the remote alone. An archive releases the branch's name and keeps its metadata and latest, so
/// `lore_revision_graph_revision_resolve` still resolves the branch by its id, and
/// `lore_revision_graph_branch_list` lists it with `include_archived`. The call ignores
/// `globals.force` and `globals.dry_run`, and `lore_storage_close` waits for it.
///
/// Where the call will archive the branch in the local store, it first reads which repository
/// instances registered in the local store have the branch as their current branch. A live one, an
/// instance record with `stale` 0, refuses the call before either location changes: the call sends
/// a `LORE_EVENT_REVISION_GRAPH_INSTANCE` for each live one and fails, with no location complete
/// event. An instance whose registration the local store can't read refuses nothing; a
/// `LORE_EVENT_LOG` warning counts such instances. At the remote, the call refuses a protected
/// branch, the repository's default branch and a branch without a branch point before it archives
/// anything, also with no location complete event, and then archives the branch at the remote. In
/// the local store, it settles a restore that stopped part way, then archives the branch, refusing
/// a protected branch, the default branch and a branch without a branch point there too. A
/// location where the branch is archived already, once such a restore is settled, reports it
/// archived and writes nothing more.
///
/// Each location that holds the branch sends a `LORE_EVENT_REVISION_GRAPH_BRANCH` with the branch's
/// record and `archived` set, then its `LORE_EVENT_REVISION_GRAPH_LOCATION_COMPLETE`, which carries
/// no error and no records where the location doesn't hold the branch. A failure at the remote
/// fails the call before it reaches the local store, so no complete event for the local store
/// follows. Where the archive succeeds at the remote and fails in the local store, a refusal there
/// included, the local store's complete event carries the error, and a call with `local` set
/// retries it.
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_GRAPH_BRANCH` | `lore_revision_graph_branch_event_data_t` | The archived branch, as one location holds it |
/// | `LORE_EVENT_REVISION_GRAPH_INSTANCE` | `lore_revision_graph_instance_event_data_t` | A live instance on the branch, which refuses the call |
/// | `LORE_EVENT_REVISION_GRAPH_LOCATION_COMPLETE` | `lore_revision_graph_location_complete_event_data_t` | One location's outcome, after its record |
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | A log line |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status` is `0` on success or the error code, with its detail in `error` |
///
/// Fails with:
/// - error code 3 (invalid arguments) for a zero `args->branch`, an unknown or closed
///   `args->store`, and location flags that contradict each other or those `args->store` was
///   opened with;
/// - error code 111 (no remote) where `remote` is set in `globals` and `args->store` has no remote;
/// - error code 48 (delete current) where a live repository instance over the local store has the
///   branch as its current branch;
/// - error code 47 (delete protected) for a protected branch;
/// - error code 49 (delete default) for the repository's default branch and a branch without a
///   branch point;
/// - error code 87 (branch not found) where no location consulted holds the branch;
/// - error code 80 (address not found) where the remote lacks a blob it names, such as the branch's
///   metadata;
/// - error code 118 (oversized) where a location holds a metadata blob larger than 1 MiB;
/// - error code 16 (not authenticated) where the call has no login or tokens the remote accepts.
///   The call starts no login: the caller logs in, with `lore_auth_login_interactive` or
///   `lore_auth_login_with_token`, and calls again, and a storage handle's open connection picks
///   up the new login within a minute. A caller that passes its own tokens in `globals` opens a
///   new storage handle with fresh ones, since an open connection keeps the tokens it connected
///   with;
/// - error codes 17 (not authorized), 28 (disconnected), 29 (not connected), 30 (maintenance) and
///   31 (slow down) where the remote refuses the call or can't be reached;
/// - error code -1 (internal) for any other failure, such as a corrupt block, or a refusal of the
///   archive at the remote that the call can't attribute, whose message the detail carries.
///
/// An event's strings, arrays and error detail are valid only during the callback invocation that
/// delivers it. This call and `lore_revision_graph_branch_archive_async` copy `args` before they
/// return, so an `_async` caller can free `args` once the call returns. A caller that passes the
/// same `globals.correlation_id` on every call over one storage handle reuses one storage session
/// per connection, as with the `lore_storage_*` calls. `args->id`, which every
/// `LORE_EVENT_REVISION_GRAPH_*` event echoes, is separate from it.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_graph_branch_archive(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionGraphBranchArchiveArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Archive a branch at each location the call consults (async variant).
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_graph_branch_archive_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionGraphBranchArchiveArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionGraphBranchSyncOptions =
    crate::revision_graph::branch_sync::LoreRevisionGraphBranchSyncOptions;

pub type LoreRevisionGraphBranchSyncArgs =
    crate::revision_graph::branch_sync::LoreRevisionGraphBranchSyncArgs;

/// Sync the local latest of `args->branch` to the revision `args->target` names.
///
/// This call does not take a cancel yet.
///
/// With no location flag or with `remote`, the call looks the target up at the remote, if
/// `args->store` has one; with `local` or `offline`, or on a storage handle without a remote, it
/// looks it up in the local store. Whatever the flags, the call writes the local store alone: the
/// branch's local latest with its latest status and latest history, and the last synchronized
/// revision where it records the branch in sync with the remote. An all-zero `args->target` names
/// the branch's latest. A hash target must be a revision whose own branch is `args->branch`, or the
/// branch point the branch starts from, and a branch-form target must name `args->branch`.
///
/// The local store holds the branch where it holds the branch's metadata; a local latest alone, as
/// a tree commit leaves it, doesn't count. Where the call consults the remote and the local store
/// lacks the branch's metadata, or the branch's name doesn't map to it there, the call first brings
/// the branch in: it copies the remote's metadata into the local store under the same id, settling
/// a restore that stopped part way, and claims the name. A branch the remote has archived gets its
/// metadata and no name.
///
/// The call moves the local latest to the target where the local latest is zero, or where the
/// target descends from it along first parents, which an ancestry walk checks. The walk reads
/// history from the remote and keeps what it fetches in the local store where the call looks the
/// target up at the remote, and reads the local store alone otherwise. `args->options.force` moves
/// the local latest to any target, and a non-zero `args->options.expected_local_latest` lets the
/// call proceed only while the local latest is that revision. The local latest moves with a
/// compare-and-swap from the value the call read, so a commit on the branch that lands first fails
/// the call, and one that lands after reports a tip collision. Where the target is the remote
/// latest, the call records the branch in sync with the remote, also where the local latest is the
/// target already. Otherwise it records the new local latest as divergent, unless the remote shows
/// that its history for the branch holds the target: a revision number on the branch, the branch
/// point, or a hash whose revision number on the branch the remote's revision list answers with
/// that hash, which takes one more request. A local sync with an all-zero target writes nothing,
/// and sends a `LORE_EVENT_REVISION_GRAPH_INSTANCE` for each repository instance registered in the
/// local store whose current branch is `args->branch`, leaving out each instance whose
/// registration the local store can't read, which a `LORE_EVENT_LOG` warning counts. The call
/// ignores `globals.force` and `globals.dry_run`, and `lore_storage_close` waits for it.
///
/// `LORE_EVENT_REVISION_GRAPH_BRANCH_SYNCED` fires before `LORE_EVENT_COMPLETE` once the call has
/// read the local latest, on success and on failure alike. On success its `local_latest` is the new
/// local latest. After a later failure, both its latests hold the local latest the call last read,
/// so a caller can retry with `args->options.expected_local_latest` set to it. A call that fails
/// before that read, such as on invalid arguments, a refused connection, or a branch the local store
/// doesn't hold that the remote can't supply, sends only `LORE_EVENT_COMPLETE`. The call sends no
/// `LORE_EVENT_REVISION_GRAPH_LOCATION_COMPLETE`.
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_GRAPH_INSTANCE` | `lore_revision_graph_instance_event_data_t` | A repository instance on the branch, from a local sync with no target |
/// | `LORE_EVENT_REVISION_GRAPH_BRANCH_SYNCED` | `lore_revision_graph_branch_synced_event_data_t` | The local latest the call read and the one it left |
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | A log line |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status` is `0` on success or the error code, with its detail in `error` |
///
/// Fails with:
/// - error code 3 (invalid arguments) for a zero `args->branch`, a malformed `args->target`, a
///   target outside the branch, an unknown or closed `args->store`, and location flags that
///   contradict each other or those `args->store` was opened with;
/// - error code 111 (no remote) where `remote` is set in `globals` and `args->store` has no remote;
/// - error code 41 (branch advanced) where the local latest isn't
///   `args->options.expected_local_latest`, or changed during the call;
/// - error code 42 (divergent) where, without `args->options.force`, the target doesn't descend
///   from the local latest along first parents, including a target that reaches it only through
///   the second parent of a merge;
/// - error code 57 (branch already exists) where bringing the branch in finds another local branch
///   holding its name, or another writer changing the branch's local metadata meanwhile;
/// - error code 87 (branch not found) where the location the call looks the target up in doesn't
///   hold the branch;
/// - error code 88 (revision not found) where that location lacks the revision `args->target`
///   names, and where the ancestry walk stops at a revision the local store lacks with no remote to
///   read it from;
/// - error code 80 (address not found) where the remote lacks a blob it names, such as the branch's
///   metadata;
/// - error code 118 (oversized) where a location holds a metadata blob larger than 1 MiB;
/// - error code 16 (not authenticated) where the call has no login or tokens the remote accepts.
///   The call starts no login: the caller logs in, with `lore_auth_login_interactive` or
///   `lore_auth_login_with_token`, and calls again, and a storage handle's open connection picks
///   up the new login within a minute. A caller that passes its own tokens in `globals` opens a
///   new storage handle with fresh ones, since an open connection keeps the tokens it connected
///   with;
/// - error codes 17 (not authorized), 28 (disconnected), 29 (not connected), 30 (maintenance) and
///   31 (slow down) where the remote refuses the call or can't be reached;
/// - error code -1 (internal) for any other failure, such as a corrupt block.
///
/// An event's strings, arrays and error detail are valid only during the callback invocation that
/// delivers it. This call and `lore_revision_graph_branch_sync_async` copy `args` before they
/// return, so an `_async` caller can free `args` once the call returns. A caller that passes the
/// same `globals.correlation_id` on every call over one storage handle reuses one storage session
/// per connection, as with the `lore_storage_*` calls. `args->id`, which every
/// `LORE_EVENT_REVISION_GRAPH_*` event echoes, is separate from it.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_graph_branch_sync(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionGraphBranchSyncArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Sync a branch's local latest to a target revision (async variant).
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_graph_branch_sync_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionGraphBranchSyncArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionGraphBranchPushOptions =
    crate::revision_graph::branch_push::LoreRevisionGraphBranchPushOptions;

pub type LoreRevisionGraphBranchPushArgs =
    crate::revision_graph::branch_push::LoreRevisionGraphBranchPushArgs;

/// Publish the local history of `args->branch` to the remote of `args->store`.
///
/// This call does not take a cancel yet.
///
/// The call always writes to the remote: `local` and `offline`, on the call or on `args->store`,
/// fail it, and `remote` means the same as no flag. It walks the branch's local history back to
/// the revision the remote holds, uploads each revision's fragments the remote lacks, creates the
/// branch on the remote on its first push, and offers each revision as the remote latest. The
/// remote checks branch protection and verifies each revision. It publishes this repository's
/// revisions alone: each revision of a linked repository that a revision links must be on the
/// remote already, and is checked there before anything is created, uploaded or offered. The
/// repository's layers are left out. The branch's tree blocks and leaf payloads must be in the
/// local store of `args->store` or on the remote.
///
/// The call reads the branch's local latest from the local store, and writes the local latest
/// once, as it finishes: the last revision the remote accepted, convergent, after a fast-forward
/// merge too, with a compare-and-swap from the local latest it read. A tree commit that moves the
/// local latest while the push runs stays in place, and the call still succeeds. Where the remote
/// latest is the local latest, and without `args->options.force` where the remote's history holds
/// the local latest and either `args->options.fast_forward_merge` is set or an earlier push
/// published it without recording it, the call succeeds without offering a revision.
/// `args->options.force` overwrites a remote latest that has moved, which branch protection still
/// governs, and `args->options.fast_forward_merge` lets the remote merge onto a remote latest that
/// has moved where the merge has no conflicts. The call ignores `globals.force` and
/// `globals.dry_run`, and `lore_storage_close` waits for it.
///
/// `LORE_EVENT_REVISION_GRAPH_BRANCH_PUSHED` fires before `LORE_EVENT_COMPLETE` once the call has
/// read the remote latest, on success and on failure alike. On success its `revision_hash` is the
/// revision to build on next, which can differ from the one committed after a fast-forward merge,
/// and its `remote_latest` is the remote latest; a caller continues from `remote_latest` where it
/// differs from `revision_hash`. On failure, `remote_latest` names the remote latest the call last
/// read and `local_latest` the local latest the call left. After error code 41, `remote_latest`
/// names the revision to reload from, and a forced `lore_revision_graph_branch_sync` to it with
/// `expected_local_latest` set to `local_latest` drops the refused revisions.
/// A call that fails before that read, such as on invalid arguments or a branch without a local
/// latest, sends only `LORE_EVENT_COMPLETE`. The call sends no
/// `LORE_EVENT_REVISION_GRAPH_LOCATION_COMPLETE`.
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_BRANCH_PUSH_FRAGMENT_PROGRESS` | `lore_branch_push_fragment_progress_event_data_t` | The upload's progress, every `globals.event_interval_ms` while it uploads fragments and once as each upload ends; it carries no `args->id` |
/// | `LORE_EVENT_BRANCH_PUSH_STATS` | `lore_branch_push_stats_event_data_t` | What the push cost, once as it finishes, at `globals.stats` 1 and above; it carries no `args->id` |
/// | `LORE_EVENT_REVISION_GRAPH_BRANCH_PUSHED` | `lore_revision_graph_branch_pushed_event_data_t` | The revision published last, the remote latest and the local latest |
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | A log line |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status` is `0` on success or the error code, with its detail in `error` |
///
/// Fails with:
/// - error code 3 (invalid arguments) for a zero `args->branch`, an unknown or closed
///   `args->store`, `local` or `offline` on the call or on `args->store`, and location flags that
///   contradict each other or those `args->store` was opened with;
/// - error code 111 (no remote) where `args->store` has no remote;
/// - error code 87 (branch not found) where the local store holds no local latest of the branch;
/// - error code 41 (branch advanced) where, without `args->options.force`, the remote latest isn't
///   the revision the push builds on, and no fast-forward merge applies, because
///   `args->options.fast_forward_merge` isn't set or the merge would conflict. A Lore Server older
///   than this version doesn't mark its refusal of such a push, which then fails with -1;
/// - error code 57 (branch already exists) where the branch's first push, or a push that restores
///   the branch the remote archived, finds another remote branch holding its name;
/// - error code 88 (revision not found) where a revision the push would offer links a revision of
///   another repository that the remote lacks;
/// - error code 80 (address not found) where the remote still lacks a fragment a revision names;
/// - error code 118 (oversized) where a blob the push reads or sends is larger than the remote or
///   the local store allows;
/// - error code 16 (not authenticated) where the call has no login or tokens the remote accepts.
///   The call starts no login: the caller logs in, with `lore_auth_login_interactive` or
///   `lore_auth_login_with_token`, and calls again, and a storage handle's open connection picks
///   up the new login within a minute. A caller that passes its own tokens in `globals` opens a
///   new storage handle with fresh ones, since an open connection keeps the tokens it connected
///   with;
/// - error code 17 (not authorized) where the remote refuses the caller, including a forced push
///   to a protected branch and a linked repository the caller can't read;
/// - error codes 28 (disconnected), 29 (not connected), 30 (maintenance) and 31 (slow down) where
///   the remote can't be reached or declines work;
/// - error code -1 (internal) for any other failure, with the remote's message for a refusal of
///   the remote.
///
/// An event's strings, arrays and error detail are valid only during the callback invocation that
/// delivers it. This call and `lore_revision_graph_branch_push_async` copy `args` before they
/// return, so an `_async` caller can free `args` once the call returns. A caller that passes the
/// same `globals.correlation_id` on every call over one storage handle reuses one storage session
/// per connection, as with the `lore_storage_*` calls. `args->id`, which every
/// `LORE_EVENT_REVISION_GRAPH_*` event echoes, is separate from it.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_graph_branch_push(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionGraphBranchPushArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Publish a branch's local history to the remote (async variant).
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_graph_branch_push_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionGraphBranchPushArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionGraphRevisionFindKeyArgs =
    crate::revision_graph::revision_find::LoreRevisionGraphRevisionFindKeyArgs;

/// Find the newest revision on the line from `args->from` whose metadata holds the key
/// `args->key`, whatever the type and the value it holds for it.
///
/// This call does not take a cancel yet.
///
/// The call walks one location: the local store where `local` or `offline` is set in `globals` or
/// was set when `args->store` was opened, or where `args->store` has no remote, and otherwise the
/// remote. It resolves `args->from` there as `lore_revision_graph_revision_resolve` does, then
/// walks back from that revision through first parents, newest first, and reads at most
/// `args->depth` revisions, the one it starts at included, or the whole line where `args->depth`
/// is 0. At the remote, the call reads the states and the metadata the local store holds from it,
/// and fetches the rest from the remote a page of revisions at a time, each page with the metadata
/// of the revisions it lists, and no further down the line than `args->depth` lets it read. It
/// stores what it fetches in the local store, as `lore_revision_graph_revision_resolve` stores what
/// it reads there. In the local store, a revision whose state or metadata the store doesn't hold
/// ends the walk without a match. The call ignores `globals.force` and `globals.dry_run`, and
/// `lore_storage_close` waits for it.
///
/// The call sends one `LORE_EVENT_REVISION_GRAPH_REVISION` for the revision it finds, with the
/// revision's hash, its number and the branch its metadata names, then the location's
/// `LORE_EVENT_REVISION_GRAPH_LOCATION_COMPLETE`, which carries no records and no error where the
/// walk finds no revision.
///
/// | Tag | Data Type | Description |
/// |-----|-----------|-------------|
/// | `LORE_EVENT_REVISION_GRAPH_REVISION` | `lore_revision_graph_revision_event_data_t` | The revision found |
/// | `LORE_EVENT_REVISION_GRAPH_LOCATION_COMPLETE` | `lore_revision_graph_location_complete_event_data_t` | The location's outcome, after its record, if any |
/// | `LORE_EVENT_LOG` | `lore_log_event_data_t` | A log line |
/// | `LORE_EVENT_COMPLETE` | `lore_complete_event_data_t` | `status` is `0` on success or the error code, with its detail in `error` |
///
/// Fails with:
/// - error code 3 (invalid arguments) for an empty `args->key` or one that is not UTF-8, a
///   malformed `args->from`, an unknown or closed `args->store`, and location flags that contradict
///   each other or those `args->store` was opened with;
/// - error code 111 (no remote) where `remote` is set in `globals` and `args->store` has no remote;
/// - error code 88 (revision not found) where the location doesn't hold the revision `args->from`
///   names, and where the walk reaches the first revision of the line or reads `args->depth`
///   revisions without a match, and error code 87 (branch not found) where the location doesn't hold
///   `args->from.branch`;
/// - error code 118 (oversized) where the location holds a revision metadata blob over 1 MiB;
/// - error code 16 (not authenticated) where the call has no login or tokens the remote accepts.
///   The call starts no login: the caller logs in, with `lore_auth_login_interactive` or
///   `lore_auth_login_with_token`, and calls again, and a storage handle's open connection picks
///   up the new login within a minute. A caller that passes its own tokens in `globals` opens a
///   new storage handle with fresh ones, since an open connection keeps the tokens it connected
///   with;
/// - error codes 17 (not authorized), 28 (disconnected), 29 (not connected), 30 (maintenance) and
///   31 (slow down) where the remote refuses the call or can't be reached;
/// - error code -1 (internal) for any other failure, such as a corrupt block, or a revision on the
///   line whose state or metadata neither the local store nor the remote holds.
///
/// An event's strings, arrays and error detail are valid only during the callback invocation that
/// delivers it. This call and `lore_revision_graph_revision_find_key_async` copy `args` before
/// they return, so an `_async` caller can free `args` and its strings once the call returns. A
/// caller that passes the same `globals.correlation_id` on every call over one storage handle
/// reuses one storage session per connection, as with the `lore_storage_*` calls. `args->id`,
/// which every `LORE_EVENT_REVISION_GRAPH_*` event echoes, is separate from it.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_graph_revision_find_key(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionGraphRevisionFindKeyArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Find the newest revision on a line whose metadata holds a key (async variant).
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_graph_revision_find_key_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionGraphRevisionFindKeyArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

pub type LoreRevisionGraphRevisionFindValueArgs =
    crate::revision_graph::revision_find::LoreRevisionGraphRevisionFindValueArgs;

/// Find the newest revision on the line from `args->from` whose metadata holds the key
/// `args->key` with the value `args->value`.
///
/// This call does not take a cancel yet.
///
/// A revision matches where its metadata holds the key with the type `args->value` names and an
/// equal value: text `25` doesn't match the number 25. A Boolean value is true where its byte is
/// not zero, so any two true values are equal. `args->value.tag` must be a `LORE_METADATA_TYPE_*`
/// value; any other is undefined behavior, which no error code reports. A
/// `LORE_METADATA_TYPE_STRING` value that is not UTF-8 fails the call with error code 3.
///
/// Otherwise the call behaves as `lore_revision_graph_revision_find_key` describes: the location
/// it walks, the walk, the events it sends, the error codes it fails with, and the lifetime of
/// `args` and of the strings, arrays and error detail of its events, with
/// `lore_revision_graph_revision_find_value_async` in place of the key's async variant.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_graph_revision_find_value(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionGraphRevisionFindValueArgs,
    callback: LoreEventCallbackConfig,
) -> i32 {
    run_synchronously(globals, args, callback, run_command)
}

/// Find the newest revision on a line whose metadata holds a key with a value (async variant).
///
/// This call does not take a cancel yet.
#[unsafe(no_mangle)]
pub extern "C" fn lore_revision_graph_revision_find_value_async(
    globals: &LoreGlobalArgs,
    args: &LoreRevisionGraphRevisionFindValueArgs,
    callback: LoreEventCallbackConfig,
) {
    run_asynchronously(globals, args, callback, dispatch_command);
}

/// Select how payloads are compressed before they are stored, over
/// `lore_storage::COMPRESSION_MODE`.
///
/// `mode` is a `lore_compression_mode_t` value, which names what each mode does.
///
/// The default attempts compression, which is wasted work for a caller whose
/// payloads arrive already compressed: the attempt reads every byte written and
/// buys nothing back. A caller that knows the shape of its own data can say so.
///
/// Applies to payloads written after the call. Content already stored keeps the
/// encoding it was written with, since every fragment records its own.
///
/// A mode selected here outranks the one a server states it prefers in the
/// environment it answers a connection with: that preference is taken only where
/// no mode has been selected yet, so a call made before the first connection
/// stands.
///
/// Returns `0` when the mode was applied and `3`
/// (`LORE_ERROR_CODE_INVALID_ARGUMENTS`) when it was not, in which case the call
/// does nothing. Rejected are any value the enum does not name, and
/// `LORE_COMPRESSION_MODE_OODLE`: `compress` refuses that mode as deprecated
/// whether or not the `oodle` feature is compiled in, so accepting it here would
/// only move the failure to the first write.
#[unsafe(no_mangle)]
pub extern "C" fn lore_set_compression_mode(mode: u32) -> i32 {
    use lore_revision::event::LoreErrorCode;

    if lore_storage::writable_compression_mode(mode).is_none() {
        return LoreErrorCode::InvalidArguments as i32;
    }
    lore_storage::COMPRESSION_MODE.store(mode, std::sync::atomic::Ordering::Relaxed);
    LoreErrorCode::None as i32
}

/// Select the level payloads are compressed at.
///
/// `level` is a zstd level, `1` through `22`, trading time spent per byte for
/// bytes stored, or `-1` for the level each codec defaults to, `6` for zstd. A
/// level outside the range a codec accepts is clamped into it, one level serving
/// every codec and each accepting its own, so `0` selects the lowest zstd has.
///
/// The `LORE_COMPRESSION_LEVEL` environment variable outranks this selection where
/// it names a level the codec accepts.
///
/// Call before the first payload is written: the level is read once, by the first
/// compression, which sizes the workspace every later one is built in.
///
/// Returns `0` when the level was selected and `1` when a payload had already
/// fixed it, in which case the selection decides nothing.
#[unsafe(no_mangle)]
pub extern "C" fn lore_set_compression_level(level: i32) -> i32 {
    if lore_storage::set_compression_level(level) {
        lore_revision::event::LoreErrorCode::None as i32
    } else {
        1
    }
}
