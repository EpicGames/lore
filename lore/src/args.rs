// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::pin::pin;

use crate::call_delegation::block_on_command;
use crate::remote::command::LoreCommand;

pub trait LoreArgs {
    fn to_command(self) -> LoreCommand;

    /// Whether this call's own arguments require the Lore service, whatever instance it names:
    /// `true` for a clone or a create whose `vfs` resolves to FUSE, a mount only the service
    /// makes. `false` for every other call, whose instance decides instead (see
    /// `instance_requires_service_given` in `call_delegation`).
    ///
    /// Read without building a command, so the caller that only wants this answer never
    /// pays for one.
    fn requires_service(&self) -> bool {
        false
    }
}

/// Runs to completion on the calling thread the handler future that `start` builds from
/// `command`, its arguments moved out of it.
///
/// The handler's future is built in place in this function's frame, sized for this command
/// alone. Not inlined, so the dispatcher's arms, which only pass the command through, hold no
/// command's future whatever the optimizer makes of them.
#[inline(never)]
pub(crate) fn run_handler<F: Future<Output = i32>>(
    command: LoreCommand,
    start: impl FnOnce(LoreCommand) -> F,
) -> i32 {
    block_on_command(pin!(start(command)))
}
