// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use clap::Parser;
use clap::error::ErrorKind;
use lore_client::cli::LoreCli;

/// A forced release refuses an empty `--holder` as it parses its arguments, before any release
/// request, rather than reading it as no holder and releasing every lock of the branch.
#[test]
fn a_forced_release_refuses_an_empty_holder() {
    let release = |holder: &str| {
        LoreCli::try_parse_from(["lore", "lock", "release", "--force", "--holder", holder])
    };
    assert!(release("alice").is_ok());
    let refused = release("").err().map(|error| error.kind());
    assert_eq!(refused, Some(ErrorKind::InvalidValue));
}
