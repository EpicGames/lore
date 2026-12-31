// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use clap::Parser;
use clap::error::ContextKind;
use clap::error::ContextValue;
use clap::error::ErrorKind;
use lore_client::cli::LoreCli;

/// Each lock option that names a user or a branch refuses an empty value as the command parses its
/// arguments, before any request, rather than reading it as none named: a release or a query would
/// cover every user's locks, an acquisition would lock for the caller, and each would take the
/// current branch, or a query every branch, for the one named. The refusal is a usage error, which
/// exits with 2, and names the option.
#[test]
fn an_option_that_names_a_user_or_a_branch_refuses_an_empty_value() {
    for command in [
        &["release", "--force", "--holder"][..],
        &["release", "--force", "--owner"],
        &["acquire", "a.psd", "--owner"],
        &["query", "--owner"],
        &["acquire", "a.psd", "--from"],
        &["acquire", "a.psd", "--branch"],
        &["status", "a.psd", "--branch"],
        &["query", "--branch"],
        &["release", "--force", "--branch"],
        &["renew", "--branch"],
    ] {
        let refusal = |value| {
            LoreCli::try_parse_from(["lore", "lock"].iter().chain(command).chain([&value])).err()
        };
        assert!(refusal("named").is_none(), "{command:?}");
        let error = refusal("").expect("an empty value is refused");
        assert_eq!(
            (error.kind(), error.exit_code()),
            (ErrorKind::InvalidValue, 2),
            "{command:?}"
        );
        let option = command.last().expect("an option");
        let named = error.get(ContextKind::InvalidArg);
        assert!(
            matches!(named, Some(ContextValue::String(named)) if named.starts_with(option)),
            "{command:?}: {named:?}"
        );
    }
}
