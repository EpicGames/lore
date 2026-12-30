// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use clap::Parser;
use clap::error::ErrorKind;
use lore_client::cli::LoreCli;

/// Each lock option that names a user refuses an empty value as the command parses its arguments,
/// before any request, rather than reading it as no user named: a release or a query would cover
/// every user's locks, and an acquisition would lock for the caller.
#[test]
fn an_option_that_names_a_user_refuses_an_empty_value() {
    for command in [
        &["release", "--force", "--holder"][..],
        &["release", "--force", "--owner"],
        &["acquire", "a.psd", "--owner"],
        &["query", "--owner"],
    ] {
        let refusal = |user| {
            LoreCli::try_parse_from(["lore", "lock"].iter().chain(command).chain([&user]))
                .err()
                .map(|error| error.kind())
        };
        assert_eq!(refusal("alice"), None, "{command:?}");
        assert_eq!(refusal(""), Some(ErrorKind::InvalidValue), "{command:?}");
    }
}
