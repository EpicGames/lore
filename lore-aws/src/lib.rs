// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

/// Calls `$method` on the client a facade enum holds, and returns that call's future.
///
/// Built without `test-util`, the facade has only its `Service` variant and the future is the
/// service client's own. Built with it, the future is a [`futures::future::Either`] of the service
/// client's future and the mock's.
#[cfg(not(feature = "test-util"))]
macro_rules! call_facade_client {
    ($facade:ident, $self:ident.$method:ident($($argument:expr),* $(,)?)) => {
        match $self {
            $facade::Service(client) => client.$method($($argument),*),
        }
    };
}

/// Calls `$method` on the client a facade enum holds, and returns that call's future.
///
/// Built without `test-util`, the facade has only its `Service` variant and the future is the
/// service client's own. Built with it, the future is a [`futures::future::Either`] of the service
/// client's future and the mock's.
#[cfg(feature = "test-util")]
macro_rules! call_facade_client {
    ($facade:ident, $self:ident.$method:ident($($argument:expr),* $(,)?)) => {
        match $self {
            $facade::Service(client) => {
                ::futures::future::Either::Left(client.$method($($argument),*))
            }
            $facade::Mock(mock) => ::futures::future::Either::Right(mock.$method($($argument),*)),
        }
    };
}

pub mod aws;
pub mod aws_error;
pub mod clients;
pub mod dynamodb;
pub mod s3;
pub mod store;
pub mod telemetry;

/// The whole-operation budget, in milliseconds, for a deployment that configures none.
///
/// The default of [`clients::TimeoutConfig`] and of the `timeout_millis` setting of the immutable
/// and mutable stores.
pub(crate) fn default_aws_timeout_millis() -> u64 {
    5_000
}
