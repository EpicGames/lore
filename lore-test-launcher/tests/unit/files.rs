// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Tests of the durations file, the profile file and the report.

use std::collections::BTreeMap;

use lore_test_launcher::files::ReportRow;
use lore_test_launcher::files::format_durations;
use lore_test_launcher::files::format_profiles;
use lore_test_launcher::files::format_report;
use lore_test_launcher::files::merge_measured;
use lore_test_launcher::files::parse_durations;
use lore_test_launcher::files::parse_profiles;
use lore_test_launcher::libtest::Counts;
use lore_test_launcher::libtest::RunTimes;
use lore_test_launcher::schedule::Cap;
use lore_test_launcher::schedule::RunProfile;

#[test]
fn durations_round_trip() {
    let durations = BTreeMap::from([
        ("lore-base/unit".to_owned(), 12.5),
        ("lore/standalone".to_owned(), 0.25),
    ]);
    assert_eq!(parse_durations(&format_durations(&durations)), durations);
}

#[test]
fn durations_skip_malformed_lines() {
    let parsed = parse_durations("a/unit\t1.5\nno tab here\nb/unit\tslow\n\nc/unit\t2\n");
    assert_eq!(
        parsed,
        BTreeMap::from([("a/unit".to_owned(), 1.5), ("c/unit".to_owned(), 2.0)])
    );
}

#[test]
fn merge_replaces_measured_and_keeps_the_rest() {
    let previous = BTreeMap::from([("a/unit".to_owned(), 1.0), ("b/unit".to_owned(), 2.0)]);
    let merged = merge_measured(
        previous,
        &[("b/unit".to_owned(), 5.0), ("c/unit".to_owned(), 3.0)],
    );
    assert_eq!(
        merged,
        BTreeMap::from([
            ("a/unit".to_owned(), 1.0),
            ("b/unit".to_owned(), 5.0),
            ("c/unit".to_owned(), 3.0)
        ])
    );
}

#[test]
fn report_has_a_line_per_binary_and_empty_counts_when_unknown() {
    let rows = [
        ReportRow {
            key: "a/unit".to_owned(),
            exe: "/t/deps/unit-1".to_owned(),
            threads: 4,
            seconds: 1.5,
            status: "ok".to_owned(),
            counts: Some(Counts {
                passed: 3,
                failed: 0,
                ignored: 1,
            }),
        },
        ReportRow {
            key: "b/standalone".to_owned(),
            exe: "/t/deps/standalone-2".to_owned(),
            threads: 0,
            seconds: 0.0,
            status: "skipped".to_owned(),
            counts: None,
        },
    ];
    let lines: Vec<Vec<String>> = format_report(&rows)
        .lines()
        .map(|line| line.split('\t').map(str::to_owned).collect())
        .collect();
    assert_eq!(lines.len(), 3);
    assert!(lines.iter().all(|fields| fields.len() == 8));
    assert_eq!(
        lines[1],
        [
            "a/unit",
            "/t/deps/unit-1",
            "4",
            "1.500",
            "ok",
            "3",
            "0",
            "1"
        ]
    );
    assert_eq!(
        lines[2],
        [
            "b/standalone",
            "/t/deps/standalone-2",
            "0",
            "0.000",
            "skipped",
            "",
            "",
            ""
        ]
    );
}

#[test]
fn profiles_round_trip_and_skip_malformed_lines() {
    let profile = RunProfile {
        threads: 45,
        wall: 371.9,
        times: RunTimes {
            busy: 1000.25,
            tail: 365.5,
            long: 2,
            spread: 269.25,
        },
        tests: 1200,
        cap: None,
    };
    let profiles = BTreeMap::from([
        ("lore-io/unit".to_owned(), profile),
        (
            "lore/standalone".to_owned(),
            RunProfile {
                cap: Some(Cap {
                    threads: 8,
                    runs: 3,
                }),
                ..profile
            },
        ),
    ]);
    let text = format_profiles(&profiles);
    assert_eq!(parse_profiles(&text), profiles);
    let with_malformed = format!("{text}a/unit\t1.5\nb/unit\tx\t1\t1\t1\t1\t1\t1\t0\t0\n");
    assert_eq!(parse_profiles(&with_malformed), profiles);
}
