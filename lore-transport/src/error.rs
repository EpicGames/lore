// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::borrow::Cow;
use std::convert::Infallible;

use lore_base::error::*;
use lore_base::types::RepositoryId;
use lore_error_set::prelude::*;
use lore_proto::lore::error::v1::lore_error_info;

use crate::grpc::address_not_found_details;
use crate::grpc::address_not_found_status;
use crate::grpc::carries_branch_advanced;

#[error_set(clone)]
pub enum ProtocolError {
    Cancelled,
    Disconnected,
    SlowDown,
    NotAuthorized,
    NotAuthenticated,
    Maintenance,
    NotFound,
    AddressNotFound,
    NoRemote,
    NotSupported,
    Oversized,
}

/// The failures of a branch push at the remote: those of any call, and the remote's refusal of a
/// push onto a branch latest that has moved on.
#[error_set(clone)]
pub enum BranchPushError {
    Cancelled,
    Disconnected,
    SlowDown,
    NotAuthorized,
    NotAuthenticated,
    Maintenance,
    NotFound,
    AddressNotFound,
    NoRemote,
    NotSupported,
    Oversized,
    BranchAdvanced,
}

impl From<ProtocolError> for BranchPushError {
    #[track_caller]
    fn from(err: ProtocolError) -> Self {
        let Err(err) = Err::<Infallible, _>(err).forward::<Self>("pushing a branch");
        err
    }
}

/// The failures of a branch create at the remote: those of any call, and the remote's refusal of
/// the create's arguments, such as the scope the branch would be in.
#[error_set(clone)]
pub enum BranchCreateError {
    Cancelled,
    Disconnected,
    SlowDown,
    NotAuthorized,
    NotAuthenticated,
    Maintenance,
    NotFound,
    AddressNotFound,
    NoRemote,
    NotSupported,
    Oversized,
    InvalidArguments,
}

impl From<ProtocolError> for BranchCreateError {
    #[track_caller]
    fn from(err: ProtocolError) -> Self {
        let Err(err) = Err::<Infallible, _>(err).forward::<Self>("creating a branch");
        err
    }
}

/// The failures of a repository rename at the remote: those of any call, a name the remote
/// refuses, and a rename the remote can have stopped after its checks passed.
#[error_set(clone)]
pub enum RepositoryRenameError {
    Cancelled,
    Disconnected,
    SlowDown,
    NotAuthorized,
    NotAuthenticated,
    Maintenance,
    NotFound,
    AddressNotFound,
    NoRemote,
    NotSupported,
    Oversized,
    AlreadyExists,
    InvalidArguments,
    RepositoryRenameIncomplete,
}

impl From<ProtocolError> for RepositoryRenameError {
    #[track_caller]
    fn from(err: ProtocolError) -> Self {
        let Err(err) = Err::<Infallible, _>(err).forward::<Self>("renaming a repository");
        err
    }
}

/// The error of the rename of `repository` that the remote answered with `status`.
///
/// `UNIMPLEMENTED` is a remote that cannot rename repositories: a server without the RPC, or one
/// whose registry has no rename. `INVALID_ARGUMENT` is a name the server or its registry refuses.
/// `ALREADY_EXISTS` is a name held by another repository or disallowed by the registry.
///
/// `ABORTED`, `INTERNAL`, `CANCELLED` and `DEADLINE_EXCEEDED` are `RepositoryRenameIncomplete`,
/// as *Order of a rename* and *Failure after the registry accepted* in the repository rename LEP
/// (`docs/proposals/2026-11-19-repository-rename.md`) describe. Once the registry has accepted, a
/// rename fails when a concurrent operation changed what the checks read, which is `ABORTED`,
/// when a store fails, which is `INTERNAL`, or when the handler is stopped, which is `CANCELLED`
/// or `DEADLINE_EXCEEDED`. Each can leave the new name in place in part, and the same rename, run
/// again, completes it, except an `ABORTED` because another repository took the name: the
/// registry holds the name, the repeat is refused, and a rename back to the old name abandons
/// the rename. They are read the same way before the registry, where a repeat is safe too. The
/// server answers `INTERNAL` when it cannot reach the registry, before any change.
///
/// `UNAVAILABLE`, `UNKNOWN` and `RESOURCE_EXHAUSTED` can also follow the registry's acceptance.
/// After `UNAVAILABLE` or `UNKNOWN` the client reconnects and sends the rename again. They surface
/// as `Disconnected` when the reconnect fails or the reconnects run out. `RESOURCE_EXHAUSTED` is
/// retried before it surfaces as `SlowDown`.
///
/// Every other status is a refusal before any change, and maps as any call's does.
#[lore_macro::test_pub]
pub(crate) fn repository_rename_error(
    status: tonic::Status,
    repository: RepositoryId,
) -> RepositoryRenameError {
    match status.code() {
        tonic::Code::Unimplemented => with_remote_reason(
            RepositoryRenameError::from(NotSupported {
                operation: "the remote cannot rename repositories".to_string(),
            }),
            &status,
        ),
        tonic::Code::InvalidArgument => RepositoryRenameError::from(InvalidArguments {
            reason: status.message().to_string(),
        }),
        tonic::Code::AlreadyExists => {
            with_remote_reason(RepositoryRenameError::from(AlreadyExists), &status)
        }
        tonic::Code::Cancelled if cancelled_unsent(&status) => {
            RepositoryRenameError::from(ProtocolError::from(status))
        }
        tonic::Code::Aborted
        | tonic::Code::Internal
        | tonic::Code::Cancelled
        | tonic::Code::DeadlineExceeded => with_remote_reason(
            RepositoryRenameError::from(RepositoryRenameIncomplete {
                repository: repository.to_string(),
            }),
            &status,
        ),
        _ => RepositoryRenameError::from(ProtocolError::from(status)),
    }
}

/// The failures of a scope request at the remote: those of any call, a scope name or ID the remote
/// holds already, and a request the remote refuses for its arguments or the scope's state.
#[error_set(clone)]
pub enum ScopeRequestError {
    Cancelled,
    Disconnected,
    SlowDown,
    NotAuthorized,
    NotAuthenticated,
    Maintenance,
    NotFound,
    AddressNotFound,
    NoRemote,
    NotSupported,
    Oversized,
    AlreadyExists,
    InvalidArguments,
}

impl From<ProtocolError> for ScopeRequestError {
    #[track_caller]
    fn from(err: ProtocolError) -> Self {
        let Err(err) = Err::<Infallible, _>(err).forward::<Self>("sending a scope request");
        err
    }
}

/// The failures of a request to the original lock service: those of any call, and a lock store the
/// remote can't use.
#[error_set(clone)]
pub enum OriginalLockError {
    Cancelled,
    Disconnected,
    SlowDown,
    NotAuthorized,
    NotAuthenticated,
    Maintenance,
    NotFound,
    AddressNotFound,
    NoRemote,
    NotSupported,
    Oversized,
    Unavailable,
}

impl From<ProtocolError> for OriginalLockError {
    #[track_caller]
    fn from(err: ProtocolError) -> Self {
        let Err(err) =
            Err::<Infallible, _>(err).forward::<Self>("calling the original lock service");
        err
    }
}

/// The failures of a request to the causal lock service: those of any call, a lock store the
/// remote can't use, an argument the service refuses, and an acquisition whose branch moved on a
/// file it reserved.
#[error_set(clone)]
pub enum CausalLockError {
    Cancelled,
    Disconnected,
    SlowDown,
    NotAuthorized,
    NotAuthenticated,
    Maintenance,
    NotFound,
    AddressNotFound,
    NoRemote,
    NotSupported,
    Oversized,
    Unavailable,
    InvalidArguments,
    BranchAdvanced,
}

impl From<ProtocolError> for CausalLockError {
    #[track_caller]
    fn from(err: ProtocolError) -> Self {
        let Err(err) = Err::<Infallible, _>(err).forward::<Self>("calling the causal lock service");
        err
    }
}

/// The `lore.error.v1.ErrorReason` [`lore_error_info`] reads from `status`.
fn lore_error_reason(status: &tonic::Status) -> Option<lore_proto::lore::error::v1::ErrorReason> {
    lore_error_info(status).map(|(reason, _)| reason)
}

/// Whether `status` says the remote's lock store is unavailable: `UNAVAILABLE` with a reason of
/// `ERROR_REASON_LOCK_STORE_UNAVAILABLE`, which a dropped connection doesn't carry.
fn lock_store_unavailable(status: &tonic::Status) -> bool {
    status.code() == tonic::Code::Unavailable
        && lore_error_reason(status)
            == Some(lore_proto::lore::error::v1::ErrorReason::LockStoreUnavailable)
}

/// The error of a request to the original lock service the remote answered with `status`: an
/// unavailable lock store ([`lock_store_unavailable`]) is `Unavailable`, and every other status
/// maps as any call's does.
#[lore_macro::test_pub]
pub(crate) fn original_lock_error(status: tonic::Status) -> OriginalLockError {
    if lock_store_unavailable(&status) {
        return with_remote_reason(OriginalLockError::from(Unavailable), &status);
    }
    OriginalLockError::from(ProtocolError::from(status))
}

/// The error of an acquisition the lock service refused past `cap` entries.
pub(crate) fn entry_cap_exceeded(cap: u32) -> Oversized {
    Oversized {
        context: format!("the lock service takes at most {cap} files in one acquisition"),
    }
}

/// The cap on the entries of one acquisition stream that `status` refuses past:
/// `RESOURCE_EXHAUSTED` with `ERROR_REASON_ENTRY_CAP`, carrying the cap in decimal in its
/// `metadata["cap"]`. A refusal whose cap is missing or doesn't parse is a malformed answer,
/// `Internal`, which carries the status. `None` for any other status, a throttle included.
pub fn entry_cap(status: &tonic::Status) -> Option<Result<u32, ProtocolError>> {
    if status.code() != tonic::Code::ResourceExhausted {
        return None;
    }
    match lore_error_info(status)? {
        (lore_proto::lore::error::v1::ErrorReason::EntryCap, info) => Some(
            info.metadata
                .get("cap")
                .and_then(|cap| cap.parse().ok())
                .ok_or_else(|| {
                    ProtocolError::internal_with_context(
                        status.clone(),
                        "reading the cap of an entry cap refusal",
                    )
                }),
        ),
        _ => None,
    }
}

/// The error of a request to the causal lock service the remote answered with `status`.
///
/// `FAILED_PRECONDITION` with an `ErrorInfo` reason ([`lore_error_reason`]) is:
/// - `ERROR_REASON_BRANCH_MOVED`, the branch moved at a confirm on a file the acquisition
///   reserved: `BranchAdvanced`, which another acquisition against the new latest revision clears.
/// - `ERROR_REASON_MOVE_SOURCE`, a source branch the acquisition can't move locks from:
///   `InvalidArguments` with the remote's reason.
/// - `ERROR_REASON_KEY_ORDER` and `ERROR_REASON_ENTRY_AFTER_END`, an order of messages the client
///   must not send: `Internal`.
///
/// `INVALID_ARGUMENT` is `InvalidArguments` with the remote's reason. `DEADLINE_EXCEEDED`,
/// the server's idle timeout or an acquisition's reservation deadline, is `Disconnected`, as the
/// call has ended and the same request on a new call can succeed. `UNAVAILABLE` for an unavailable
/// lock store ([`lock_store_unavailable`]) is `Unavailable`. `PERMISSION_DENIED`, a throttle's
/// `RESOURCE_EXHAUSTED`, any other `UNAVAILABLE` and every other status map as any call's does. A
/// refusal at the entry cap never reaches this map: `AcquireFailure` and `handle_error` read it
/// first.
#[lore_macro::test_pub]
pub(crate) fn causal_lock_error(status: tonic::Status) -> CausalLockError {
    use lore_proto::lore::error::v1::ErrorReason;
    match status.code() {
        tonic::Code::FailedPrecondition => match lore_error_reason(&status) {
            Some(ErrorReason::BranchMoved) => with_remote_reason(
                CausalLockError::from(BranchAdvanced {
                    reason: Cow::Borrowed(
                        "it changed a file the acquisition reserved; acquire the lock again",
                    ),
                }),
                &status,
            ),
            Some(ErrorReason::MoveSource) => CausalLockError::from(InvalidArguments {
                reason: status.message().to_string(),
            }),
            Some(ErrorReason::KeyOrder | ErrorReason::EntryAfterEnd) => {
                CausalLockError::internal_with_context(
                    status,
                    "the causal lock service refused the order of an acquisition's messages",
                )
            }
            _ => CausalLockError::from(ProtocolError::from(status)),
        },
        tonic::Code::InvalidArgument => CausalLockError::from(InvalidArguments {
            reason: status.message().to_string(),
        }),
        tonic::Code::DeadlineExceeded => {
            with_remote_reason(CausalLockError::from(Disconnected), &status)
        }
        _ if lock_store_unavailable(&status) => {
            with_remote_reason(CausalLockError::from(Unavailable), &status)
        }
        _ => CausalLockError::from(ProtocolError::from(status)),
    }
}

impl From<tonic::Status> for ProtocolError {
    fn from(value: tonic::Status) -> Self {
        match value.code() {
            tonic::Code::Unavailable | tonic::Code::Unknown => ProtocolError::from(Disconnected),
            tonic::Code::Cancelled if cancelled_unsent(&value) => ProtocolError::from(Disconnected),
            tonic::Code::Unauthenticated => {
                with_remote_reason(ProtocolError::from(NotAuthenticated), &value)
            }
            tonic::Code::PermissionDenied => {
                with_remote_reason(ProtocolError::from(NotAuthorized), &value)
            }
            tonic::Code::NotFound => ProtocolError::from(NotFound),
            tonic::Code::FailedPrecondition => match address_not_found_details(&value) {
                Some(error) => ProtocolError::from(error),
                None => ProtocolError::internal_with_context(value, "remote rejected the request"),
            },
            tonic::Code::ResourceExhausted => {
                with_remote_reason(ProtocolError::from(SlowDown), &value)
            }
            tonic::Code::OutOfRange => ProtocolError::from(Oversized {
                context: value.message().to_string(),
            }),
            tonic::Code::Unimplemented => ProtocolError::from(NotSupported {
                operation: value.message().to_string(),
            }),
            _ => ProtocolError::internal(value.to_string()),
        }
    }
}

/// The hyper errors in the source chain of `status`.
pub(crate) fn hyper_errors(status: &tonic::Status) -> impl Iterator<Item = &hyper::Error> {
    causes(status).filter_map(|error| error.downcast_ref::<hyper::Error>())
}

/// The errors `status` was made from, the one it wraps first.
fn causes(status: &tonic::Status) -> impl Iterator<Item = &(dyn std::error::Error + 'static)> {
    std::iter::successors(std::error::Error::source(status), |&error| error.source())
}

/// Whether hyper cancelled the call `status` reports before handing it to a connection, as it does
/// for a call queued on a connection that closes before taking it.
fn cancelled_unsent(status: &tonic::Status) -> bool {
    hyper_errors(status).any(hyper::Error::is_canceled)
}

/// Whether the remote may have carried out the call `status` reports as failed: not where the
/// connection couldn't be made, or closed before it took the call, nor where the remote answered
/// that it throttled the call. An answer of the remote's wraps no error, and a stream reset does.
#[lore_macro::test_pub]
pub(crate) fn may_have_run(status: &tonic::Status) -> bool {
    let throttled =
        status.code() == tonic::Code::ResourceExhausted && causes(status).next().is_none();
    !throttled
        && !cancelled_unsent(status)
        && !causes(status).any(<dyn std::error::Error>::is::<tonic::ConnectError>)
}

/// The error of a branch push the remote answered with `status`: `FAILED_PRECONDITION` with the
/// details of Lore Server's refusal of a push onto a branch latest that has moved, a push that
/// isn't a fast-forward or a fast-forward merge that conflicts
/// ([`branch_advanced_status`](crate::grpc::branch_advanced_status)), is `BranchAdvanced`, with
/// the remote's reason on its trace. Every other status maps as any call's does, a hook's
/// `FAILED_PRECONDITION` and an older Lore Server's refusal, which carry no details, included.
#[lore_macro::test_pub]
pub(crate) fn branch_push_error(status: tonic::Status) -> BranchPushError {
    if status.code() == tonic::Code::FailedPrecondition && carries_branch_advanced(&status) {
        return with_remote_reason(BranchPushError::from(BranchAdvanced::SYNC), &status);
    }
    BranchPushError::from(ProtocolError::from(status))
}

/// The error of a branch create the remote answered with `status`: `FAILED_PRECONDITION` without
/// the details of an address the remote doesn't hold ([`address_not_found_details`]) is
/// `InvalidArguments` with the remote's reason. Lore Server refuses so a branch it can't put in its
/// scope: the restore of a branch whose scope a purge removed or has marked, a new branch that
/// would inherit such a scope from an archived branch, and a create that names a scope that isn't
/// live; a branch-create hook can refuse so too. Every other status maps as any call's does.
#[lore_macro::test_pub]
pub(crate) fn branch_create_error(status: tonic::Status) -> BranchCreateError {
    if status.code() == tonic::Code::FailedPrecondition
        && address_not_found_details(&status).is_none()
    {
        return BranchCreateError::from(InvalidArguments {
            reason: status.message().to_string(),
        });
    }
    BranchCreateError::from(ProtocolError::from(status))
}

/// The error of the scope request `verb`, such as `scope create`, that the remote answered with
/// `status`. `UNIMPLEMENTED`, a server that predates `verb`, is `NotSupported` naming `verb`, and
/// `ALREADY_EXISTS` is `AlreadyExists`. `NOT_FOUND` is `NotFound`. `AlreadyExists` and `NotFound`
/// keep the remote's reason, which names the scope, on their trace. `INVALID_ARGUMENT`, a name or
/// an ID the remote refuses, and `FAILED_PRECONDITION`, a write the scope's state refuses, such as
/// a rename of an archived scope, are `InvalidArguments` with the remote's reason. Every other
/// status maps as any call's does.
#[lore_macro::test_pub]
pub(crate) fn scope_request_error(status: tonic::Status, verb: &str) -> ScopeRequestError {
    match status.code() {
        tonic::Code::Unimplemented => ScopeRequestError::from(NotSupported {
            operation: format!("{verb}, as the server doesn't support it and needs updating"),
        }),
        tonic::Code::AlreadyExists => {
            with_remote_reason(ScopeRequestError::from(AlreadyExists), &status)
        }
        tonic::Code::NotFound => with_remote_reason(ScopeRequestError::from(NotFound), &status),
        tonic::Code::InvalidArgument | tonic::Code::FailedPrecondition => {
            ScopeRequestError::from(InvalidArguments {
                reason: status.message().to_string(),
            })
        }
        _ => ScopeRequestError::from(ProtocolError::from(status)),
    }
}

/// `error` with the message of `status`, the remote's reason for the refusal or the slow down, on
/// its trace when the remote gave one.
fn with_remote_reason<E: ErrorSet>(mut error: E, status: &tonic::Status) -> E {
    if !status.message().is_empty() {
        error.push_context(status.message());
    }
    error
}

impl From<ProtocolError> for tonic::Status {
    fn from(value: ProtocolError) -> Self {
        let msg = value.to_string();
        match value {
            ProtocolError::NotAuthenticated(_) => {
                tonic::Status::new(tonic::Code::Unauthenticated, msg)
            }
            ProtocolError::NotAuthorized(_) => {
                tonic::Status::new(tonic::Code::PermissionDenied, msg)
            }
            ProtocolError::SlowDown(_) => tonic::Status::new(tonic::Code::ResourceExhausted, msg),
            ProtocolError::NotFound(_) => tonic::Status::new(tonic::Code::NotFound, msg),
            ProtocolError::AddressNotFound(error) => address_not_found_status(&error, msg),
            ProtocolError::Oversized(_) => tonic::Status::new(tonic::Code::OutOfRange, msg),
            ProtocolError::Disconnected(_) | ProtocolError::Maintenance(_) => {
                tonic::Status::new(tonic::Code::Unavailable, msg)
            }
            ProtocolError::NotSupported(_) => tonic::Status::new(tonic::Code::Unimplemented, msg),
            ProtocolError::Cancelled(_) => tonic::Status::new(tonic::Code::Cancelled, msg),
            ProtocolError::NoRemote(_) | ProtocolError::Internal(_) => {
                tonic::Status::new(tonic::Code::Internal, msg)
            }
        }
    }
}
