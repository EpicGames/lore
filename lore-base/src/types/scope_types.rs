// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use super::Context;

/// A scope's identifier, a 16-byte value its creator generates.
pub type ScopeId = Context;

/// A scope as its metadata describes it. The default scope has an empty creator and a zero
/// `created`, and an archived scope an empty name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scope {
    pub id: ScopeId,
    pub name: String,
    pub creator: String,
    /// The time the scope was created, in milliseconds since the Unix epoch.
    pub created: u64,
    pub archived: bool,
}
