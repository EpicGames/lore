// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Tests of the JSON reader.

use lore_test_launcher::json::Json;

#[test]
fn parses_every_kind_of_value() {
    let value = Json::parse(
        r#" {"null": null, "yes": true, "no": false, "number": -12.5e1, "zero": 0,
            "text": "a", "list": [1, [], {}], "empty": {}} "#,
    )
    .unwrap();
    assert_eq!(value.get("null"), Some(&Json::Null));
    assert_eq!(value.get("yes").and_then(Json::as_bool), Some(true));
    assert_eq!(value.get("no").and_then(Json::as_bool), Some(false));
    assert_eq!(value.get("number"), Some(&Json::Number(-125.0)));
    assert_eq!(value.get("zero"), Some(&Json::Number(0.0)));
    assert_eq!(value.get("text").and_then(Json::as_str), Some("a"));
    assert_eq!(
        value.get("list"),
        Some(&Json::Array(vec![
            Json::Number(1.0),
            Json::Array(Vec::new()),
            Json::Object(Vec::new())
        ]))
    );
    assert_eq!(value.get("empty"), Some(&Json::Object(Vec::new())));
    assert_eq!(value.get("missing"), None);
    assert_eq!(Json::Null.get("text"), None);
    assert_eq!(Json::Null.as_str(), None);
    assert_eq!(Json::Null.as_bool(), None);
}

#[test]
fn reads_the_escapes_of_a_string() {
    let value = Json::parse(r#""C:\\target\\out \"q\" \/ \b\f\n\r\t \u00e9 \ud83d\ude00 é""#);
    assert_eq!(
        value.as_ref().and_then(Json::as_str),
        Some("C:\\target\\out \"q\" / \u{8}\u{c}\n\r\t \u{e9} \u{1f600} é")
    );
}

#[test]
fn takes_the_first_of_two_members_of_one_name() {
    let value = Json::parse(r#"{"a": 1, "a": 2}"#).unwrap();
    assert_eq!(value.get("a"), Some(&Json::Number(1.0)));
}

#[test]
fn refuses_text_that_is_not_one_value() {
    for text in [
        "",
        "   ",
        "running 1 test",
        "{} {}",
        "{\"a\": 1",
        "{\"a\" 1}",
        "{\"a\": 1,}",
        "{a: 1}",
        "[1, 2",
        "[1 2]",
        "[1,]",
        "\"unterminated",
        "\"a control \u{1} character\"",
        "\"\\x\"",
        "\"\\u12\"",
        "\"\\u12G4\"",
        "\"\\ud83d\"",
        "\"\\ud83d\\u0041\"",
        "\"\\ude00\"",
        "01",
        "-",
        "1.",
        "1e",
        "+1",
        "truth",
        "nul",
    ] {
        assert_eq!(Json::parse(text), None, "{text:?}");
    }
}

#[test]
fn nests_up_to_its_limit() {
    let nested = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
    assert!(Json::parse(&nested(128)).is_some());
    let number_in_128 = format!("{}1{}", "[".repeat(128), "]".repeat(128));
    assert!(Json::parse(&number_in_128).is_some());
    let object_in_128 = format!("{}{{}}{}", "[".repeat(127), "]".repeat(127));
    assert!(Json::parse(&object_in_128).is_some());
    let object_in_129 = format!("{}{{}}{}", "[".repeat(128), "]".repeat(128));
    assert_eq!(Json::parse(&object_in_129), None);
    assert_eq!(Json::parse(&nested(129)), None);
    assert_eq!(Json::parse(&nested(100_000)), None);
}
