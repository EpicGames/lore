// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Tests of the record file format, the spool and its list of test binaries.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::PathBuf;

use lore_base::test_util::TempDir;
use lore_test_launcher::record::Malformed;
use lore_test_launcher::record::Record;
use lore_test_launcher::record::RecordError;
use lore_test_launcher::record::SpoolAction;
use lore_test_launcher::record::decode;
use lore_test_launcher::record::encode;
use lore_test_launcher::record::lock_test_binaries;
use lore_test_launcher::record::read_new_records;
use lore_test_launcher::record::test_binaries;
use lore_test_launcher::record::write_test_binaries;
use lore_test_launcher::record::write_to_spool;

fn sample(sequence: u128) -> Record {
    Record {
        sequence,
        exe: PathBuf::from("/target/release/deps/unit-0123abcd"),
        args: vec![
            OsString::from("filter"),
            OsString::from("--exact"),
            OsString::new(),
        ],
        cwd: PathBuf::from("/work/lore base"),
        env: vec![
            (
                OsString::from("CARGO_PKG_NAME"),
                OsString::from("lore-base"),
            ),
            (OsString::from("EMPTY"), OsString::new()),
            (OsString::from("WITH=EQUALS"), OsString::from("a=b\nc")),
        ],
    }
}

#[test]
fn record_round_trips() {
    let record = sample(42);
    assert_eq!(decode(&encode(&record).unwrap()).unwrap(), record);
}

#[test]
fn record_without_args_or_env_round_trips() {
    let record = Record {
        args: Vec::new(),
        env: Vec::new(),
        ..sample(1)
    };
    assert_eq!(decode(&encode(&record).unwrap()).unwrap(), record);
}

#[cfg(unix)]
#[test]
fn record_keeps_bytes_that_are_not_utf8_on_unix() {
    use std::os::unix::ffi::OsStringExt;
    let mut record = sample(7);
    record.args.push(OsString::from_vec(vec![0xff, 0xfe, b'x']));
    assert_eq!(decode(&encode(&record).unwrap()).unwrap(), record);
}

/// A record cut short ends without its final NUL byte where the cut falls inside a field, and
/// early where it falls after one.
#[test]
fn truncated_record_is_an_error() {
    let bytes = encode(&sample(3)).unwrap();
    let first_field_end = bytes.iter().position(|&byte| byte == 0).unwrap() + 1;
    for length in [0, 1, bytes.len() / 2, bytes.len() - 1] {
        let expected = if bytes[..length].ends_with(&[0]) {
            Malformed::EndsEarly
        } else {
            Malformed::NoFinalNul
        };
        assert_eq!(decode(&bytes[..length]), Err(expected), "length {length}");
    }
    assert_eq!(decode(&bytes[..first_field_end]), Err(Malformed::EndsEarly));
}

#[test]
fn record_with_extra_fields_is_an_error() {
    let mut bytes = encode(&sample(3)).unwrap();
    bytes.extend_from_slice(b"extra\0");
    assert_eq!(decode(&bytes), Err(Malformed::FieldsPastEnd));
}

#[test]
fn file_of_another_format_is_an_error() {
    assert_eq!(decode(b"something else\x00"), Err(Malformed::OtherFormat));
}

#[test]
fn spool_returns_each_record_once_in_sequence_order() {
    let spool = TempDir::new("lore-test-launcher-spool-order-");
    write_to_spool(spool.path(), &sample(20)).unwrap();
    write_to_spool(spool.path(), &sample(10)).unwrap();
    std::fs::write(spool.child("partial.tmp"), b"half").unwrap();
    let mut seen = HashSet::new();

    let first: Vec<u128> = read_new_records(spool.path(), &mut seen)
        .unwrap()
        .into_iter()
        .map(|record| record.unwrap().sequence)
        .collect();
    assert_eq!(first, [10, 20]);

    write_to_spool(spool.path(), &sample(30)).unwrap();
    let second: Vec<u128> = read_new_records(spool.path(), &mut seen)
        .unwrap()
        .into_iter()
        .map(|record| record.unwrap().sequence)
        .collect();
    assert_eq!(second, [30]);
}

#[test]
fn spool_reports_an_unreadable_record() {
    let spool = TempDir::new("lore-test-launcher-spool-bad-");
    let bad = spool.child("1-1.rec");
    std::fs::write(&bad, b"garbage").unwrap();
    let records = read_new_records(spool.path(), &mut HashSet::new()).unwrap();
    assert_eq!(records.len(), 1);
    assert!(
        matches!(
            &records[0],
            Err(RecordError::InFile { path, malformed: Malformed::NoFinalNul }) if *path == bad
        ),
        "{:?}",
        records[0]
    );
}

#[test]
fn child_env_leaves_out_the_spool_and_takes_the_given_test_threads() {
    let mut record = sample(5);
    record.env.push((
        OsString::from(lore_test_launcher::record::SPOOL_VAR),
        OsString::from("/tmp/spool"),
    ));
    record
        .env
        .push((OsString::from("RUST_TEST_THREADS"), OsString::from("2")));
    let mut expected = sample(5).env;
    expected.push((OsString::from("RUST_TEST_THREADS"), OsString::from("44")));
    assert_eq!(record.child_env(Some(std::ffi::OsStr::new("44"))), expected);
    assert_eq!(record.child_env(None), sample(5).env);
}

/// A recorded variable named in another case is the variable on Windows, which compares names
/// regardless of case, and another variable elsewhere.
#[test]
fn recorded_variable_names_compare_as_the_operating_system_compares_them() {
    let mut record = sample(5);
    record
        .env
        .push((OsString::from("rust_test_nocapture"), OsString::from("1")));
    record
        .env
        .push((OsString::from("rust_test_threads"), OsString::from("2")));
    let lowercase_threads = (OsString::from("rust_test_threads"), OsString::from("2"));
    if cfg!(windows) {
        assert_eq!(record.env_var("RUST_TEST_NOCAPTURE"), Some("1"));
        assert!(!record.child_env(None).contains(&lowercase_threads));
    } else {
        assert_eq!(record.env_var("RUST_TEST_NOCAPTURE"), None);
        assert!(record.child_env(None).contains(&lowercase_threads));
    }
    assert_eq!(record.env_var("rust_test_nocapture"), Some("1"));
}

/// A reader of the list of test binaries waits while the launcher holds its lock, and reads the
/// list the launcher wrote before it released the lock.
#[test]
fn the_list_of_test_binaries_is_read_once_the_launcher_releases_its_lock() {
    let spool = TempDir::new("lore-test-launcher-spool-list-");
    let lock = lock_test_binaries(spool.path()).unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    let spool_path = spool.path().to_path_buf();
    let reader = std::thread::spawn(move || {
        let list = test_binaries(&spool_path);
        let _ = sender.send(());
        list
    });
    assert_eq!(
        receiver.recv_timeout(std::time::Duration::from_millis(200)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout),
        "the reader did not wait for the lock"
    );
    let listed = vec![
        PathBuf::from(
            "/w/target/debug/build/launched/65691c88cafc24a8/out/passing-65691c88cafc24a8",
        ),
        PathBuf::from("/w/target/release/deps/with space-0123abcd"),
    ];
    write_test_binaries(spool.path(), &listed).unwrap();
    lock.unlock().unwrap();
    assert_eq!(reader.join().unwrap().unwrap(), listed);
}

#[test]
fn an_empty_list_of_test_binaries_reads_as_none() {
    let spool = TempDir::new("lore-test-launcher-spool-empty-");
    drop(lock_test_binaries(spool.path()).unwrap());
    write_test_binaries(spool.path(), &[]).unwrap();
    assert_eq!(test_binaries(spool.path()).unwrap(), Vec::<PathBuf>::new());
}

/// A list that is missing once the lock is released is an error, not a list of no test binary.
#[test]
fn a_missing_list_of_test_binaries_is_an_error() {
    let spool = TempDir::new("lore-test-launcher-spool-missing-");
    assert!(matches!(
        test_binaries(spool.path()),
        Err(RecordError::Io {
            action: SpoolAction::LockTestBinaries,
            ..
        })
    ));
    drop(lock_test_binaries(spool.path()).unwrap());
    assert!(matches!(
        test_binaries(spool.path()),
        Err(RecordError::Io {
            action: SpoolAction::ReadTestBinaries,
            ..
        })
    ));
}
