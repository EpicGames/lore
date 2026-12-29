// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Tests of the durations file, the profile file and the report.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use lore_base::test_util::TempDir;
use lore_test_launcher::files::ReportRow;
use lore_test_launcher::files::TIMES_DIR_VAR;
use lore_test_launcher::files::Times;
use lore_test_launcher::files::format_durations;
use lore_test_launcher::files::format_profiles;
use lore_test_launcher::files::format_report;
use lore_test_launcher::files::parse_durations;
use lore_test_launcher::files::parse_profiles;
use lore_test_launcher::files::shared_times_root;
use lore_test_launcher::files::write_replacing;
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

/// Times with the wall time `seconds` and a run profile of `threads` threads of each of `keys`.
fn times_of(keys: &[&str], seconds: f64, threads: usize) -> Times {
    let profile = RunProfile {
        threads,
        wall: seconds,
        times: RunTimes {
            busy: 2.0,
            tail: 0.5,
            long: 1,
            spread: 1.5,
        },
        tests: 4,
        cap: None,
    };
    Times {
        durations: keys.iter().map(|&key| (key.to_owned(), seconds)).collect(),
        profiles: keys.iter().map(|&key| (key.to_owned(), profile)).collect(),
    }
}

#[test]
fn an_update_takes_the_newer_times_and_keeps_the_rest() {
    let older = times_of(&["a/unit", "b/unit"], 1.0, 2);
    let updated = older.updated_with(times_of(&["b/unit", "c/unit"], 5.0, 3));
    let key = str::to_owned;
    assert_eq!(
        updated.durations,
        BTreeMap::from([
            (key("a/unit"), 1.0),
            (key("b/unit"), 5.0),
            (key("c/unit"), 5.0)
        ])
    );
    let threads = updated.profiles.into_iter();
    assert_eq!(
        threads
            .map(|(key, profile)| (key, profile.threads))
            .collect::<Vec<_>>(),
        [(key("a/unit"), 2), (key("b/unit"), 3), (key("c/unit"), 3)]
    );
}

#[test]
fn times_round_trip_through_their_directory() {
    let dir = TempDir::new("launcher-times-round-trip-");
    let times = times_of(&["a/unit", "b/standalone"], 1.5, 4);
    times.write(dir.path());
    assert_eq!(Times::read(dir.path()), times);
}

/// A directory without the files, a file that is a directory and one that isn't UTF-8 give no
/// times.
#[test]
fn times_that_cannot_be_read_are_none() {
    let dir = TempDir::new("launcher-times-unreadable-");
    assert_eq!(Times::read(&dir.child("missing")), Times::default());
    std::fs::create_dir(dir.child("durations.tsv")).unwrap();
    std::fs::write(dir.child("profile.tsv"), b"a/unit\t\xff\n").unwrap();
    assert_eq!(Times::read(dir.path()), Times::default());
}

/// While two writers replace a file at once, a reader sees the whole text of one of them, and no
/// temporary file is left.
#[test]
fn a_file_written_by_two_at_once_is_never_torn() {
    let dir = TempDir::new("launcher-times-torn-");
    let path = dir.child("durations.tsv");
    let texts = [
        "a/unit\t1.000\n".repeat(5000),
        "b/unit\t2.000\n".repeat(9000),
    ];
    write_replacing(&path, &texts[0]).unwrap();
    let writing = AtomicBool::new(true);
    std::thread::scope(|scope| {
        let writers: Vec<_> = texts
            .iter()
            .map(|text| {
                let path = &path;
                scope.spawn(move || {
                    // Windows refuses a replacement while the reader has the file open.
                    let written = (0..200)
                        .filter(|_| write_replacing(path, text).is_ok())
                        .count();
                    assert!(written > 0);
                })
            })
            .collect();
        let reader = scope.spawn(|| {
            while writing.load(Ordering::Relaxed) {
                if let Ok(read) = std::fs::read_to_string(&path) {
                    assert!(texts.contains(&read), "read {} bytes", read.len());
                }
            }
        });
        let written: Vec<_> = writers.into_iter().map(|writer| writer.join()).collect();
        writing.store(false, Ordering::Relaxed);
        reader.join().unwrap();
        for result in written {
            result.unwrap();
        }
    });
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

/// The root of the shared times with the environment `variables`.
fn root_with(variables: &[(&str, &str)]) -> Option<PathBuf> {
    shared_times_root(|name| {
        variables
            .iter()
            .find(|(variable, _)| *variable == name)
            .map(|(_, value)| OsString::from(value))
    })
}

/// A variable that places the user's cache directory on this platform, and that directory.
fn cache_dir() -> ([(&'static str, &'static str); 1], PathBuf) {
    if cfg!(windows) {
        ([("LOCALAPPDATA", "/cache")], PathBuf::from("/cache"))
    } else if cfg!(target_os = "macos") {
        ([("HOME", "/home")], PathBuf::from("/home/Library/Caches"))
    } else {
        ([("HOME", "/home")], PathBuf::from("/home/.cache"))
    }
}

#[test]
fn the_shared_times_are_in_the_users_cache_directory() {
    let ([variable], cache) = cache_dir();
    let root = Some(cache.join("lore-test-launcher"));
    assert_eq!(root_with(&[variable]), root);
    assert_eq!(
        root_with(&[variable, (TIMES_DIR_VAR, ""), ("CI", "")]),
        root
    );
    assert_eq!(root_with(&[]), None);
}

#[cfg(not(any(windows, target_os = "macos")))]
#[test]
fn an_absolute_xdg_cache_home_holds_the_shared_times() {
    let home = ("HOME", "/home");
    assert_eq!(
        root_with(&[home, ("XDG_CACHE_HOME", "/xdg")]),
        Some(PathBuf::from("/xdg/lore-test-launcher"))
    );
    assert_eq!(
        root_with(&[home, ("XDG_CACHE_HOME", "xdg")]),
        Some(PathBuf::from("/home/.cache/lore-test-launcher"))
    );
}

#[test]
fn a_run_in_ci_shares_times_only_in_the_directory_named() {
    let ([variable], _) = cache_dir();
    assert_eq!(root_with(&[variable, ("CI", "true")]), None);
    assert_eq!(
        root_with(&[variable, ("CI", "true"), (TIMES_DIR_VAR, "/times")]),
        Some(PathBuf::from("/times"))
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
