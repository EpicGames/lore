// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Coverage for [`is_valid_name`], in particular the segment rules that keep
//! a name stable through the URL parsing in [`parse_url`], and for the URLs [`parse_url`]
//! refuses.
use lore_revision::repository::MAX_NAME_LEN;
use lore_revision::repository::is_valid_name;
use lore_revision::repository::parse_url;

#[test]
fn accepts_names_with_dots_inside_segments() {
    for name in ["my-repo", "org/my-repo", "my.repo", "org/v1.2/repo_a"] {
        assert!(is_valid_name(name), "{name} should be valid");
    }
}

#[test]
fn rejects_dot_segments() {
    for name in [".", "..", "./repo", "org/../other", "org/repo/..", "../.."] {
        assert!(!is_valid_name(name), "{name} should be rejected");
    }
}

#[test]
fn rejects_dot_leading_segments() {
    // Not just the traversal-like `.` and `..`: any leading dot is rejected.
    for name in [
        "...",
        ".hidden",
        ".lore",
        "org/...",
        "org/.git",
        "org/.git/repo",
    ] {
        assert!(!is_valid_name(name), "{name} should be rejected");
    }
}

#[test]
fn rejects_empty_segments() {
    for name in ["", "/", "//", "/repo", "repo/", "repo//", "org//repo"] {
        assert!(!is_valid_name(name), "{name} should be rejected");
    }
}

#[test]
fn rejects_disallowed_characters_and_oversized_names() {
    for name in ["repo name", "org\\repo", "repo!", "org/repö"] {
        assert!(!is_valid_name(name), "{name} should be rejected");
    }
    assert!(is_valid_name(&"a".repeat(MAX_NAME_LEN)));
    assert!(!is_valid_name(&"a".repeat(MAX_NAME_LEN + 1)));
}

#[test]
fn every_valid_name_survives_url_parsing() {
    // The point of the segment rules: a valid name is returned unchanged by
    // `parse_url`, so the repository a client asks for is the one it created.
    for name in ["repo", "org/repo", "org/v1.2/repo_a", "org/a.b.c/d-e"] {
        let (_remote_url, parsed) = parse_url(&format!("lores://host/{name}"), false)
            .unwrap_or_else(|err| panic!("{name} should parse: {err}"));
        assert_eq!(parsed, name);
    }
}

#[test]
fn rejected_names_are_the_ones_url_parsing_rewrites() {
    // URL parsing rewrites each of these.
    // Tested because the parse_url logic dictates what kind of names we can allow.
    // If parse_url changes, the is_valid_name logic needs to be re-evaluated.
    for (url_name, parsed_as) in [("repo/", "repo"), ("/repo/test//", "repo/test")] {
        assert!(!is_valid_name(url_name), "{url_name} should be rejected");
        let parsed = parse_url(&format!("lores://host/{url_name}"), false)
            .map_or_default(|(_remote_url, name)| name);
        assert_eq!(parsed, parsed_as, "for {url_name}");
    }
}

#[test]
fn rejects_urls_with_a_question_mark_or_hash() {
    for url in [
        "lores://host/org/qname?draft",
        "lores://host/org/qname#draft",
        "lores://host/org/qname?",
        "lores://host/org/qname#",
        "lores://host:41337/qname?a#b",
    ] {
        for allow_no_remote in [false, true] {
            assert_rejected(url, allow_no_remote);
        }
    }
    // Without a scheme the default one applies, so the URL is parsed the same way.
    assert_rejected("host/qname?draft", false);
}

fn assert_rejected(url: &str, allow_no_remote: bool) {
    let result = parse_url(url, allow_no_remote);
    assert!(
        result.as_ref().is_err_and(|err| err.is_invalid_arguments()),
        "{url} should be rejected with allow_no_remote {allow_no_remote}, got {result:?}"
    );
}

#[test]
fn rejects_urls_that_do_not_parse() {
    for url in ["lores://host:99999/qname", "lores://[::1/qname"] {
        for allow_no_remote in [false, true] {
            assert_rejected(url, allow_no_remote);
        }
    }
}

#[test]
fn rejects_urls_without_a_host() {
    for allow_no_remote in [false, true] {
        assert_rejected("lore:///qname", allow_no_remote);
    }
}

#[test]
fn rejects_urls_without_a_name() {
    for url in ["lores://host/", "lores://host", "lores://host:41337//"] {
        for allow_no_remote in [false, true] {
            assert_rejected(url, allow_no_remote);
        }
    }
}

#[test]
fn accepts_urls_without_a_question_mark_or_hash() {
    let parsed = parse_url("lores://host:41337/org/qname", false).map_err(|err| err.to_string());
    assert_eq!(
        parsed,
        Ok(("lores://host:41337".to_string(), "org/qname".to_string()))
    );
}

#[test]
fn rejects_urls_with_a_dot_segment() {
    for path in [
        "../other",
        "./repo",
        "org/../other",
        "org/./repo",
        "org/..",
        "org/.",
        "org/repo/..",
        "org/repo/../",
        "org/%2e%2e/other",
        "org/%2E%2E/other",
        "org/.%2e/other",
        "org/%2e./other",
        "org/%2e/repo",
        "org/%2E",
    ] {
        for allow_no_remote in [false, true] {
            assert_rejected(&format!("lores://host:41337/{path}"), allow_no_remote);
        }
        assert_rejected(&format!("host/{path}"), false);
    }
    // The parser trims these, removes tabs and newlines, and splits on `\` for `https`. For
    // `https` it also reads the host after `https:` with any number of `/` or `\`, so a later
    // `://` is in the path.
    for url in [
        "https:/host/org/../x://",
        "https:\\\\host\\org\\..\\x://y",
        "lores://host/org/x/.. ",
        "lores://host/org/x/..\u{1}",
        " lores://host/org/../x",
        "lores://host/org/.\t./x",
        "lores://host/org/.\n/x",
        "https://host/org/..\\other",
        "https://host\\org\\..\\other",
        "host/org/../a:/\t/x",
        "host:/\t/../other",
    ] {
        assert_rejected(url, false);
    }
}

#[test]
fn accepts_dots_that_are_not_a_dot_segment() {
    for name in [
        "org/my.repo",
        "org/..x",
        "org/x..",
        "org/.x/repo",
        "org/%2e%2ex",
    ] {
        let parsed = parse_url(&format!("lores://host/{name}"), false)
            .map(|(_remote_url, parsed)| parsed)
            .map_err(|err| err.to_string());
        assert_eq!(parsed, Ok(name.to_string()));
    }
}
