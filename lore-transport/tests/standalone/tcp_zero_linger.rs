// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! How the channels of a process close, as `LORE_TCP_ZERO_LINGER` decides. A process reads the
//! variable once, so these run in a process of their own that sets it before anything reads it:
//! to `1`, to `True` for [`a_lazy_channel_resets_its_connection_when_its_runtime_drops`], or,
//! for [`a_channel_ends_its_connections_stream_without_the_variable`], not at all. The process
//! names no socket in `LORE_UDS_SOCKET`, whatever the environment it starts in, so its channels go
//! over TCP.

#[path = "../support/channel_close.rs"]
mod channel_close;

use lore_base::test_util::own_process::OWN_PROCESS_VAR;
use lore_base::test_util::own_process::test_in;
use lore_transport::grpc::connect_channel;
use lore_transport::grpc::connect_channel_lazy;
use lore_transport::grpc::tcp::ZERO_LINGER_ENV;
use lore_transport::grpc::tcp::zero_linger;
use lore_transport::uds::SOCKET_ENV;

use self::channel_close::assert_reset;
use self::channel_close::read_after_the_channel_closes;
use self::channel_close::read_after_the_runtime_drops;

/// The test whose process sets the variable to `True`.
const SET_TO_TRUE: &str = "a_lazy_channel_resets_its_connection_when_its_runtime_drops";

/// The test whose process leaves the variable unset.
const WITHOUT_THE_VARIABLE: &str = "a_channel_ends_its_connections_stream_without_the_variable";

/// A constructor because the environment is process-wide: this runs before the harness starts the
/// threads that would make writing to it a data race.
/// Every process of the binary runs it, so it acts only in the child that runs one of this module's
/// tests.
#[ctor::ctor]
fn set_zero_linger() {
    if !lore_base::test_util::own_process::runs_test_of(module_path!()) {
        return;
    }
    let test = std::env::var(OWN_PROCESS_VAR).unwrap_or_default();
    // Safety: constructors run before `main`, so this is the single-threaded window where writing
    // to the environment has no reader to race.
    unsafe {
        std::env::remove_var(SOCKET_ENV);
        if test == test_in(module_path!(), WITHOUT_THE_VARIABLE) {
            std::env::remove_var(ZERO_LINGER_ENV);
        } else if test == test_in(module_path!(), SET_TO_TRUE) {
            std::env::set_var(ZERO_LINGER_ENV, "True");
        } else {
            std::env::set_var(ZERO_LINGER_ENV, "1");
        }
    }
}

/// A channel the process connects ends its connection with a reset when it is dropped and HTTP/2
/// ends the connection.
#[test]
fn a_channel_resets_its_connection_when_it_closes() {
    lore_base::own_process!();
    assert!(zero_linger());

    assert_reset(read_after_the_channel_closes(connect_channel));
}

/// A channel that connects at its first call ends its connection with a reset when the runtime it
/// ran on drops it, in a process that sets the variable to `True`.
#[test]
fn a_lazy_channel_resets_its_connection_when_its_runtime_drops() {
    lore_base::own_process!();
    assert!(zero_linger());

    assert_reset(read_after_the_runtime_drops(|endpoint| {
        std::future::ready(Ok(connect_channel_lazy(endpoint)))
    }));
}

/// Without the variable, a channel ends its connection's stream when the runtime it ran on drops
/// it.
#[test]
fn a_channel_ends_its_connections_stream_without_the_variable() {
    lore_base::own_process!();
    assert!(!zero_linger());

    let read = read_after_the_runtime_drops(connect_channel);

    assert!(read.is_ok(), "the connection ended with {read:?}");
}
