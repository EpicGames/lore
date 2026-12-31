// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore_error_set::prelude::*;

#[error_set]
pub enum UnhandledError {
    InvalidArguments,
}

// Re-export all FFI error types from lore-error (the single source of truth)
pub(crate) use lore_base::error::AddressNotFound;
pub(crate) use lore_base::error::AlreadyExists;
pub(crate) use lore_base::error::AlreadyLinked;
pub(crate) use lore_base::error::BranchAdvanced;
pub(crate) use lore_base::error::BranchAlreadyExists;
pub(crate) use lore_base::error::BranchNotFound;
pub(crate) use lore_base::error::Cancelled;
pub(crate) use lore_base::error::Conflict;
pub(crate) use lore_base::error::Damaged;
pub(crate) use lore_base::error::DeleteCurrent;
pub(crate) use lore_base::error::DeleteDefault;
pub(crate) use lore_base::error::DeleteProtected;
pub(crate) use lore_base::error::Disconnected;
pub(crate) use lore_base::error::Divergent;
pub(crate) use lore_base::error::FileNotFound;
pub(crate) use lore_base::error::IdenticalMetadata;
pub(crate) use lore_base::error::InvalidAddress;
pub(crate) use lore_base::error::InvalidArguments;
pub(crate) use lore_base::error::InvalidNodeHierarchy;
pub(crate) use lore_base::error::InvalidPath;
pub(crate) use lore_base::error::LayerNotFound;
pub(crate) use lore_base::error::LinkDivergent;
pub(crate) use lore_base::error::LinkNotFound;
pub(crate) use lore_base::error::LinkPathNotFound;
pub(crate) use lore_base::error::LinkPinsDiverge;
pub(crate) use lore_base::error::LocalModifications;
pub(crate) use lore_base::error::LockChainBehind;
pub(crate) use lore_base::error::LockContention;
pub(crate) use lore_base::error::LockIndeterminate;
pub(crate) use lore_base::error::LockNotFound;
pub(crate) use lore_base::error::LockNotOwned;
pub(crate) use lore_base::error::Maintenance;
pub(crate) use lore_base::error::MaxHistorySearchDepth;
pub(crate) use lore_base::error::MissingIdentity;
pub(crate) use lore_base::error::NoRemote;
pub(crate) use lore_base::error::NodeNotFound;
pub(crate) use lore_base::error::NotALayer;
pub(crate) use lore_base::error::NotALink;
pub(crate) use lore_base::error::NotAuthenticated;
pub(crate) use lore_base::error::NotAuthorized;
pub(crate) use lore_base::error::NotConnected;
pub(crate) use lore_base::error::NotFound;
pub(crate) use lore_base::error::NotSupported;
pub(crate) use lore_base::error::NothingStaged;
pub(crate) use lore_base::error::Oversized;
pub(crate) use lore_base::error::PayloadNotFound;
pub(crate) use lore_base::error::RepositoryAlreadyExists;
pub(crate) use lore_base::error::RepositoryNotFound;
pub(crate) use lore_base::error::RepositoryRenameIncomplete;
pub(crate) use lore_base::error::RevisionNotFound;
pub(crate) use lore_base::error::SharedStoreNotFound;
pub(crate) use lore_base::error::SlowDown;
pub(crate) use lore_base::error::TokenNotFound;
pub(crate) use lore_base::error::Unavailable;
pub(crate) use lore_base::error::WouldBlock;
pub(crate) use lore_base::error::WriteRequired;
pub(crate) use lore_base::error::forward_refusal_or;
pub(crate) use lore_base::error::is_absent;
pub(crate) use lore_base::error::is_damaged;
pub(crate) use lore_base::error::is_refusal;

#[error_set]
pub enum StateErrors {
    Cancelled,
    NodeNotFound,
    LinkNotFound,
    LinkPinsDiverge,
    NotFound,
    RevisionNotFound,
    WriteRequired,
    Oversized,
    InvalidArguments,
    InvalidPath,
    InvalidNodeHierarchy,
    AddressNotFound,
    Disconnected,
    Maintenance,
    NoRemote,
    NotAuthenticated,
    NotAuthorized,
    NotConnected,
    NotSupported,
    PayloadNotFound,
    SlowDown,
    AlreadyLinked,
    BranchAdvanced,
    BranchAlreadyExists,
    BranchNotFound,
    Conflict,
    DeleteCurrent,
    DeleteDefault,
    DeleteProtected,
    Divergent,
    FileNotFound,
    IdenticalMetadata,
    LayerNotFound,
    LinkPathNotFound,
    LocalModifications,
    LockNotFound,
    LockNotOwned,
    MaxHistorySearchDepth,
    NotALayer,
    NotALink,
    NothingStaged,
    RepositoryAlreadyExists,
    RepositoryNotFound,
    SharedStoreNotFound,
    TokenNotFound,
    MissingIdentity,
}

impl StateErrors {
    /// Whether the store asked for less work or the request was cancelled: a failure no fallback
    /// may answer.
    pub fn is_slow_down_or_cancelled(&self) -> bool {
        self.is_slow_down() || self.is_cancelled()
    }
}

/// Reduces a fallible result to an optional value, holding back the failures
/// the caller must still see.
///
/// `propagate` selects those failures; they are forwarded into `Target` with
/// their variant preserved. Every other failure becomes `Ok(None)`, letting a
/// caller that already handles an absent value reuse that path without
/// distinguishing absence from failure — while keeping a failure it does need
/// to act on from vanishing into it.
#[track_caller]
pub(crate) fn absent_unless<T, Source, Target>(
    result: Result<T, Source>,
    propagate: impl FnOnce(&Source) -> bool,
    context: &str,
) -> Result<Option<T>, Target>
where
    Source: ErrorSet,
    Target: ErrorSet,
{
    match result {
        Ok(value) => Ok(Some(value)),
        Err(err) if propagate(&err) => Err(err).forward_any::<Target>(context),
        Err(_) => Ok(None),
    }
}

/// Whether `error` is the remote's refusal of the caller or a cancel of the call.
pub(crate) fn refused_or_cancelled<E: FfiError>(error: &E) -> bool {
    is_refusal(error) || error.ffi_code() == Cancelled::FFI_CODE
}

/// Whether `error` is a throttled request or a cancel of the call.
pub(crate) fn slowed_or_cancelled<E: FfiError>(error: &E) -> bool {
    error.ffi_code() == SlowDown::FFI_CODE || error.ffi_code() == Cancelled::FFI_CODE
}

/// [`absent_unless`] holding back a refusal of the caller and a cancel of the call. `Target` must
/// declare both refusal variants, as [`forward_refusal_or`] requires, and `Cancelled`, so none can
/// become `Internal`.
#[lore_macro::test_pub]
#[track_caller]
pub(crate) fn absent_unless_refused<T, Source, Target>(
    result: Result<T, Source>,
    context: &str,
) -> Result<Option<T>, Target>
where
    Source: ErrorSet + FfiError,
    Target: ErrorSet + Has<NotAuthenticated> + Has<NotAuthorized> + Has<Cancelled>,
{
    absent_unless(result, refused_or_cancelled, context)
}

/// [`forward_refusal_or`] holding back a cancel of the call as well: `error` forwarded into
/// `Target` when it is a refusal of the caller or a cancel, which keeps its variant there, and
/// `otherwise(error)` when it is any other failure.
#[track_caller]
pub(crate) fn forward_refusal_or_cancel<Source, Target>(
    error: Source,
    context: &str,
    otherwise: impl FnOnce(Source) -> Target,
) -> Target
where
    Source: ErrorSet + FfiError,
    Target: ErrorSet + Has<NotAuthenticated> + Has<NotAuthorized> + Has<Cancelled>,
{
    if error.ffi_code() != Cancelled::FFI_CODE {
        return forward_refusal_or(error, context, otherwise);
    }
    let Err(target) = Err::<std::convert::Infallible, Source>(error).forward_any::<Target>(context);
    target
}
