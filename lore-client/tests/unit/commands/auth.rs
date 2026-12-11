// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::HashMap;

use lore::interface::LoreAuthUserInfoEventData;
use lore::interface::LoreEvent;
use lore::interface::LoreGlobalArgs;
use lore::interface::LoreString;
use lore_client::commands::auth::resolve_user_ids_with;

#[test]
fn resolve_user_ids_keeps_resolved_names_when_command_fails() {
    let ids = vec![LoreString::from("alice"), LoreString::from("bob")];
    let names = resolve_user_ids_with(LoreGlobalArgs::default(), ids, |_, _, callback| {
        if let Some(callback) = callback {
            callback(&LoreEvent::AuthUserInfo(LoreAuthUserInfoEventData {
                id: LoreString::from("alice"),
                name: LoreString::from("Alice"),
            }));
        }
        1
    });

    assert_eq!(
        names,
        HashMap::from([("alice".to_string(), "Alice".to_string())])
    );
}

#[test]
fn resolve_user_ids_without_ids_runs_no_command() {
    let names = resolve_user_ids_with(LoreGlobalArgs::default(), Vec::new(), |_, _, _| {
        panic!("an empty list of user ids must not run a lookup")
    });

    assert!(names.is_empty());
}
