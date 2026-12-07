// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use lore_revision::util::path::RelativePath;
use lore_revision::util::symlink::LinkTextError;
use lore_revision::util::symlink::MAX_SYMLINK_TEXT_BYTES;
use lore_revision::util::symlink::is_root_ignore_file_path;
use lore_revision::util::symlink::is_windows_device_name;
use lore_revision::util::symlink::link_depth;
use lore_revision::util::symlink::validate_link_text;

#[test]
fn valid_text_passes_at_its_depth() {
    assert!(validate_link_text(".", 0).is_ok());
    assert!(validate_link_text("a", 0).is_ok());
    assert!(validate_link_text("a/b", 0).is_ok());
    assert!(validate_link_text("..", 1).is_ok());
    assert!(validate_link_text("../a", 1).is_ok());
    assert!(validate_link_text("../../a/b", 2).is_ok());
    assert!(validate_link_text("..", 2).is_ok());
}

#[test]
fn invalid_text_is_refused_with_its_reason() {
    assert_eq!(
        validate_link_text("", 0),
        Err(LinkTextError::EmptyComponent)
    );
    assert_eq!(validate_link_text("/a", 0), Err(LinkTextError::NotRelative));
    assert_eq!(
        validate_link_text("a/", 0),
        Err(LinkTextError::EmptyComponent)
    );
    assert_eq!(
        validate_link_text("a//b", 0),
        Err(LinkTextError::EmptyComponent)
    );
    assert_eq!(
        validate_link_text("a/./b", 0),
        Err(LinkTextError::EmptyComponent)
    );
    assert_eq!(
        validate_link_text("a/../b", 2),
        Err(LinkTextError::ParentAfterName)
    );
    assert_eq!(
        validate_link_text("../..", 1),
        Err(LinkTextError::ClimbsPastBoundary)
    );
    assert_eq!(
        validate_link_text(".lore", 0),
        Err(LinkTextError::ReservedNodeName)
    );
    assert_eq!(
        validate_link_text(".urc", 0),
        Err(LinkTextError::ReservedNodeName)
    );
    assert_eq!(
        validate_link_text("a/.lore/b", 0),
        Err(LinkTextError::ReservedNodeName)
    );
    assert_eq!(
        validate_link_text("a\\b", 0),
        Err(LinkTextError::ResolvesElsewhere)
    );
    assert_eq!(
        validate_link_text("C:/a", 0),
        Err(LinkTextError::ResolvesElsewhere)
    );
    assert_eq!(
        validate_link_text("trail.", 0),
        Err(LinkTextError::ResolvesElsewhere)
    );
    assert_eq!(
        validate_link_text("a::$DATA", 0),
        Err(LinkTextError::ResolvesElsewhere)
    );
    assert_eq!(validate_link_text("CON", 0), Err(LinkTextError::DeviceName));
    assert_eq!(
        validate_link_text("com1.txt", 0),
        Err(LinkTextError::DeviceName)
    );
    assert_eq!(
        validate_link_text("lpt9", 0),
        Err(LinkTextError::DeviceName)
    );
    assert_eq!(
        validate_link_text("com¹", 0),
        Err(LinkTextError::DeviceName)
    );
    assert_eq!(
        validate_link_text("lpt³", 0),
        Err(LinkTextError::DeviceName)
    );
    assert_eq!(validate_link_text("conx", 0), Ok(()));
    assert_eq!(
        validate_link_text("a\nb", 0),
        Err(LinkTextError::ControlCharacter)
    );
    assert_eq!(
        validate_link_text(&"x".repeat(MAX_SYMLINK_TEXT_BYTES + 1), 0),
        Err(LinkTextError::TooLong)
    );
    assert!(validate_link_text(&"x".repeat(MAX_SYMLINK_TEXT_BYTES), 0).is_ok());
}

#[test]
fn device_names_match_in_any_case_and_with_any_extension() {
    assert!(is_windows_device_name("CON"));
    assert!(is_windows_device_name("con"));
    assert!(is_windows_device_name("Con.txt"));
    assert!(is_windows_device_name("COM1"));
    assert!(is_windows_device_name("Lpt9.log"));
    assert!(!is_windows_device_name(""));
    assert!(!is_windows_device_name("console"));
    assert!(!is_windows_device_name("com10"));
}

#[test]
fn depth_counts_directories_below_the_boundary() {
    assert_eq!(link_depth(&RelativePath::new().join("alias")), 0);
    assert_eq!(
        link_depth(&RelativePath::new().join("a").join("b").join("x")),
        2
    );
}

#[test]
fn the_root_ignore_file_path_is_recognized_in_any_case() {
    assert!(is_root_ignore_file_path(
        &RelativePath::new().join(".loreignore")
    ));
    assert!(is_root_ignore_file_path(
        &RelativePath::new().join(".LOREIGNORE")
    ));
    assert!(is_root_ignore_file_path(
        &RelativePath::new().join(".urcignore")
    ));
    assert!(!is_root_ignore_file_path(
        &RelativePath::new().join("a").join(".loreignore")
    ));
    assert!(!is_root_ignore_file_path(
        &RelativePath::new().join(".loreignore2")
    ));
}

#[test]
fn sentinel_content_carries_tag_reason_and_second_line() {
    use lore_revision::util::symlink::SentinelReason;
    use lore_revision::util::symlink::sentinel_content;
    let content = sentinel_content(SentinelReason::Broken, "Versions/A");
    let mut lines = content.lines();
    assert_eq!(lines.next(), Some("lore-symbolic-link/1 broken"));
    assert_eq!(lines.next(), Some("Versions/A"));
    assert!(
        lines
            .next()
            .is_some_and(|line| line.starts_with("Lore did not create"))
    );
}

#[test]
fn sentinel_matches_its_node_by_text_or_address() {
    use lore_base::types::Address;
    use lore_revision::util::symlink::SentinelReason;
    use lore_revision::util::symlink::sentinel_content;
    use lore_revision::util::symlink::sentinel_matches;
    let address = Address::default();
    let content = sentinel_content(SentinelReason::Invalid, "../escape");
    assert!(sentinel_matches(&content, Some("../escape"), &address));
    assert!(!sentinel_matches(&content, Some("other"), &address));
    // A sentinel whose second line holds the address matches on the address, and one with an
    // unknown version still counts.
    let addressed = "lore-symbolic-link/9 broken\n".to_owned() + &address.to_string() + "\n";
    assert!(sentinel_matches(&addressed, None, &address));
    assert!(!sentinel_matches(
        "not a sentinel\n../escape\n",
        Some("../escape"),
        &address
    ));
    assert!(!sentinel_matches(
        "lore-symbolic-link/x broken\n../escape\n",
        Some("../escape"),
        &address
    ));
}

#[test]
fn sentinel_second_line_holds_text_or_address() {
    use lore_base::types::Address;
    use lore_revision::util::symlink::sentinel_second_line;
    let address = Address::default();
    assert_eq!(sentinel_second_line(Some("a/b"), &address), "a/b");
    // Text with a control character falls back to the address.
    let with_control = "a\nb";
    assert_eq!(
        sentinel_second_line(Some(with_control), &address),
        address.to_string()
    );
    assert_eq!(sentinel_second_line(None, &address), address.to_string());
}
