// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use lore_revision::dependency::merge::EdgeChange;

/// The tags of a dependency, `None` for no dependency.
type Tags = Option<&'static [&'static str]>;

/// Merges a dependency the base holds with the tags `before`, the merged side with `held` and the
/// target with `own`, and answers the tags the target is left with.
fn merged(before: Tags, held: Tags, own: Tags) -> Option<Vec<Box<str>>> {
    let [before, held, own] = [before, held, own].map(boxed);
    match EdgeChange::between(before, held) {
        Some(change) => change.made_to(own),
        None => own,
    }
}

fn boxed(tags: Tags) -> Option<Vec<Box<str>>> {
    tags.map(|tags| tags.iter().map(|&tag| tag.into()).collect())
}

/// What either side added is added, what either removed is removed, tags the same way, a dependency
/// one side removed and the other changed the tags of stays, and one both took every tag from goes,
/// as `lore file dependency remove` removes one it takes the last tag from.
#[test]
fn a_dependency_is_merged_with_what_the_target_made_of_it() {
    let cases: &[(Tags, Tags, Tags, Tags)] = &[
        // Added by one side, by the other, and by both.
        (None, Some(&["s"]), None, Some(&["s"])),
        (None, None, Some(&["t"]), Some(&["t"])),
        (
            None,
            Some(&["s", "x"]),
            Some(&["t", "x"]),
            Some(&["s", "t", "x"]),
        ),
        (None, Some(&[]), None, Some(&[])),
        (None, Some(&[]), Some(&["t"]), Some(&["t"])),
        // Changed by neither.
        (Some(&["b"]), Some(&["b"]), Some(&["b"]), Some(&["b"])),
        // Removed by one side, by the other, and by both.
        (Some(&["b"]), None, Some(&["b"]), None),
        (Some(&[]), None, Some(&[]), None),
        (Some(&["b"]), Some(&["b"]), None, None),
        (Some(&["b"]), None, None, None),
        // Removed by one side and retagged by the other.
        (Some(&["b"]), None, Some(&["b", "t"]), Some(&["b", "t"])),
        (Some(&["b", "c"]), None, Some(&["b"]), Some(&["b"])),
        (Some(&["b"]), Some(&["b", "s"]), None, Some(&["b", "s"])),
        // Retagged by one side, by the other, and by both.
        (Some(&["b"]), Some(&["s"]), Some(&["b"]), Some(&["s"])),
        (Some(&["b"]), Some(&["b"]), Some(&["t"]), Some(&["t"])),
        (
            Some(&["b", "c", "d"]),
            Some(&["b", "c", "s"]),
            Some(&["b", "d", "t"]),
            Some(&["b", "s", "t"]),
        ),
        (Some(&[]), Some(&["s"]), Some(&[]), Some(&["s"])),
        // Every tag taken, by both sides together.
        (Some(&["b", "c"]), Some(&["b"]), Some(&["c"]), None),
        // Left without tags by the merged side, which holds it so.
        (Some(&["b"]), Some(&[]), Some(&["b"]), Some(&[])),
    ];
    for &(before, held, own, expected) in cases {
        assert_eq!(
            merged(before, held, own),
            boxed(expected),
            "base {before:?}, merged side {held:?}, target {own:?}"
        );
    }
}
