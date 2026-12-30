// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::io::ErrorKind;
use std::path::PathBuf;

use lore_base::test_util::*;

#[test]
fn removes_the_directory_on_drop() {
    let path = {
        let temp = TempDir::new("lore-test-util-drop-");
        std::fs::write(temp.child("file.txt"), b"contents").expect("write");
        temp.path().to_path_buf()
    };
    assert_eq!(
        path.exists(),
        keep_test_data(),
        "{path:?} should be gone once the TempDir is dropped, \
             unless {KEEP_TEST_DATA_VAR} asked for it to stay"
    );
}

#[test]
fn removes_the_directory_while_unwinding() {
    // Removal has to happen on the failing path too, not just when a test
    // returns normally.
    let captured = std::sync::Arc::new(std::sync::Mutex::new(PathBuf::new()));
    let inner = std::sync::Arc::clone(&captured);
    let result = std::panic::catch_unwind(move || {
        let temp = TempDir::new("lore-test-util-panic-");
        *inner.lock().expect("lock") = temp.path().to_path_buf();
        panic!("as a failing assertion would");
    });
    assert!(result.is_err(), "the closure was supposed to panic");
    let path = captured.lock().expect("lock").clone();
    assert_eq!(
        path.exists(),
        keep_test_data(),
        "{path:?} should be gone after unwinding, \
             unless {KEEP_TEST_DATA_VAR} asked for it to stay"
    );
}

#[test]
fn temp_file_holds_what_was_written() {
    let file = TempFile::with_contents("lore-test-util-file-", b"scratch content");
    assert_eq!(
        std::fs::read(file.path()).expect("read back"),
        b"scratch content",
        "the file must hold exactly what it was created with"
    );
}

#[test]
fn temp_file_goes_on_drop() {
    let path = {
        let file = TempFile::with_contents("lore-test-util-file-drop-", b"x");
        file.path().to_path_buf()
    };
    assert_eq!(
        path.exists(),
        keep_test_data(),
        "{path:?} should be gone once the TempFile is dropped, \
             unless {KEEP_TEST_DATA_VAR} asked for it to stay"
    );
}

#[test]
fn temp_file_goes_while_unwinding() {
    let captured = std::sync::Arc::new(std::sync::Mutex::new(PathBuf::new()));
    let inner = std::sync::Arc::clone(&captured);
    let result = std::panic::catch_unwind(move || {
        let file = TempFile::with_contents("lore-test-util-file-panic-", b"x");
        *inner.lock().expect("lock") = file.path().to_path_buf();
        panic!("as a failing assertion would");
    });
    assert!(result.is_err(), "the closure was supposed to panic");
    let path = captured.lock().expect("lock").clone();
    assert_eq!(
        path.exists(),
        keep_test_data(),
        "{path:?} should be gone after unwinding, \
             unless {KEEP_TEST_DATA_VAR} asked for it to stay"
    );
}

/// The one test that covers the `keep` branch of both `Drop` impls.
///
/// It needs a child process: `keep_test_data` caches its answer in a
/// `OnceLock`, so the variable cannot be flipped part-way through a run. The
/// child creates a guard and records where it put it; the parent checks that
/// the path outlived the child, and removes it.
#[test]
fn keep_test_data_leaves_them_on_disk() {
    const RECORD_VAR: &str = "LORE_TEST_UTIL_RECORD_TO";
    const TEST_NAME: &str = "test_util::keep_test_data_leaves_them_on_disk";

    if let Some(record_to) = std::env::var_os(RECORD_VAR) {
        let dir = TempDir::new("lore-test-util-kept-dir-");
        let file = TempFile::with_contents("lore-test-util-kept-file-", b"kept");
        let record = format!("{}\n{}", dir.path().display(), file.path().display());
        std::fs::write(record_to, record).expect("record the paths");
        return;
    }

    let record = TempDir::new("lore-test-util-record-");
    let record_to = record.child("paths");
    let status = std::process::Command::new(std::env::current_exe().expect("this test binary"))
        .args(["--exact", TEST_NAME, "--nocapture"])
        .env(KEEP_TEST_DATA_VAR, "1")
        .env(RECORD_VAR, &record_to)
        .status()
        .expect("run the child");
    assert!(status.success(), "the child run should have passed");

    let recorded = std::fs::read_to_string(&record_to).expect("read the recorded paths");
    let mut lines = recorded.lines();
    let kept_dir = PathBuf::from(lines.next().expect("a directory path"));
    let kept_file = PathBuf::from(lines.next().expect("a file path"));

    assert!(
        kept_dir.is_dir(),
        "{kept_dir:?} should have survived the child, which had {KEEP_TEST_DATA_VAR} set"
    );
    assert!(
        kept_file.is_file(),
        "{kept_file:?} should have survived the child, which had {KEEP_TEST_DATA_VAR} set"
    );

    // Nothing owns these now: the child deliberately let them go.
    let _ = std::fs::remove_dir_all(&kept_dir);
    let _ = std::fs::remove_file(&kept_file);
}

/// A directory made on the disk is in the one [`DISK_DIR_VAR`] names, and in the system temp
/// directory where the variable is unset or empty, and one made by [`TempDir::new`] is in the
/// system temp directory either way.
///
/// It needs a child process for each value, as [`disk_dir`] reads the variable once.
#[test]
fn a_directory_on_the_disk_is_in_the_one_the_variable_names() {
    const RECORD_VAR: &str = "LORE_TEST_UTIL_RECORD_PARENTS_TO";
    const TEST_NAME: &str = "test_util::a_directory_on_the_disk_is_in_the_one_the_variable_names";

    let parent_of = |dir: &TempDir| dir.path().parent().expect("a parent").to_path_buf();
    if let Some(record_to) = std::env::var_os(RECORD_VAR) {
        let on_disk = parent_of(&TempDir::on_disk("lore-test-util-on-disk-"));
        let in_temp = parent_of(&TempDir::new("lore-test-util-in-temp-"));
        let record = format!("{}\n{}", on_disk.display(), in_temp.display());
        std::fs::write(record_to, record).expect("record the parents");
        return;
    }

    let disk = TempDir::new("lore-test-util-disk-");
    let temp = parent_of(&disk);
    let record_to = disk.child("parents");
    for (value, expected) in [
        (Some(disk.path().as_os_str()), disk.path()),
        (Some("".as_ref()), &temp),
        (None, &temp),
    ] {
        let mut child = std::process::Command::new(std::env::current_exe().expect("this binary"));
        child
            .args(["--exact", TEST_NAME, "--nocapture"])
            .env_remove(DISK_DIR_VAR)
            .envs(value.map(|value| (DISK_DIR_VAR, value)))
            .env(RECORD_VAR, &record_to);
        assert!(child.status().expect("run the child").success());

        let recorded = std::fs::read_to_string(&record_to).expect("read the recorded parents");
        let parents: Vec<_> = recorded.lines().map(std::path::Path::new).collect();
        assert_eq!(parents, [expected, &temp], "{value:?}");
    }
}

#[test]
fn names_do_not_collide() {
    let first = TempDir::new("lore-test-util-unique-");
    let second = TempDir::new("lore-test-util-unique-");
    assert_ne!(
        first.path(),
        second.path(),
        "two directories asked for with the same prefix must not collide"
    );
}

/// A connection to the closed port is refused, on every platform the tests run on.
#[test]
fn a_closed_port_refuses_connections() {
    let connected = std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], CLOSED_PORT)),
        std::time::Duration::from_secs(5),
    );

    assert_eq!(
        connected.err().map(|err| err.kind()),
        Some(ErrorKind::ConnectionRefused)
    );
}

/// Names, for a copy of this binary running [`a_child_that_writes_and_waits`], a line to write to
/// stdout first.
const CHILD_LINE_VAR: &str = "LORE_TEST_UTIL_CHILD_LINE";

/// Names, for a copy of this binary running [`a_child_that_writes_and_waits`], how many bytes to
/// write to stdout after its line, before it ends without waiting.
const CHILD_BYTES_VAR: &str = "LORE_TEST_UTIL_CHILD_BYTES";

/// Names, for a copy of this binary running [`a_child_that_writes_and_waits`], a file to add a byte
/// to every 50 ms while it waits, so its parent can tell it still runs.
const CHILD_BEATS_VAR: &str = "LORE_TEST_UTIL_CHILD_BEATS";

/// How long [`a_child_that_writes_and_waits`] waits where asked, which ends a copy no parent killed.
const CHILD_WAITS_FOR: std::time::Duration = std::time::Duration::from_secs(30);

/// How long a test gives a copy of this binary to start, however loaded the machine.
const CHILD_STARTS_WITHIN: std::time::Duration = std::time::Duration::from_secs(120);

/// Where [`CHILD_LINE_VAR`] names a line, writes it to stdout, then either writes the bytes
/// [`CHILD_BYTES_VAR`] asks for and ends, or waits [`CHILD_WAITS_FOR`], adding a byte to the file
/// [`CHILD_BEATS_VAR`] names every 50 ms, as a child that hangs does; returns at once otherwise.
#[test]
fn a_child_that_writes_and_waits() {
    let Some(line) = std::env::var_os(CHILD_LINE_VAR) else {
        return;
    };
    let mut stdout = std::io::stdout();
    std::io::Write::write_all(
        &mut stdout,
        format!("{}\n", line.to_string_lossy()).as_bytes(),
    )
    .expect("write the line");
    if let Some(bytes) = std::env::var(CHILD_BYTES_VAR)
        .ok()
        .and_then(|bytes| bytes.parse::<usize>().ok())
    {
        std::io::Write::write_all(&mut stdout, &vec![b'x'; bytes]).expect("write the bytes");
        std::io::Write::flush(&mut stdout).expect("flush stdout");
        return;
    }
    std::io::Write::flush(&mut stdout).expect("flush stdout");
    let beats = std::env::var_os(CHILD_BEATS_VAR);
    let until = std::time::Instant::now() + CHILD_WAITS_FOR;
    while std::time::Instant::now() < until {
        if let Some(beats) = &beats {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(beats)
                .expect("open the beats file");
            std::io::Write::write_all(&mut file, b".").expect("add a beat");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// A copy of this binary running [`a_child_that_writes_and_waits`], which writes `line` and waits.
fn waiting_child(line: &str) -> std::process::Command {
    let mut command = std::process::Command::new(std::env::current_exe().expect("this binary"));
    command
        .args([
            "test_util::a_child_that_writes_and_waits",
            "--exact",
            "--nocapture",
        ])
        .env(CHILD_LINE_VAR, line);
    command
}

/// The bytes in the file at `path`, none where it doesn't exist yet.
fn beats_in(path: &std::path::Path) -> u64 {
    std::fs::metadata(path).map_or(0, |beats| beats.len())
}

/// `spawned_output_within` kills a child still running at its bound, answers no status, and
/// carries the output the child wrote before, within the bound and the waits that follow it; the
/// child has ended by then, as its beats file stops growing. The bound counts from the child's
/// first beat, so a slow start can't end it early.
#[test]
fn a_child_past_its_bound_is_killed_with_the_output_it_wrote() {
    let scratch = TempDir::new("lore-test-util-child-beats-");
    let beats = scratch.child("beats");
    let mut child = waiting_child("written before the wait")
        .env(CHILD_BEATS_VAR, &beats)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("start the child");
    let started_by = std::time::Instant::now() + CHILD_STARTS_WITHIN;
    while beats_in(&beats) == 0 && std::time::Instant::now() < started_by {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    if beats_in(&beats) == 0 {
        let _ = child.kill();
        panic!("the child didn't beat within {CHILD_STARTS_WITHIN:?}");
    }
    let bound = std::time::Duration::from_secs(1);
    let started = std::time::Instant::now();

    let output = child::spawned_output_within(child, bound);

    let elapsed = started.elapsed();
    let beaten = beats_in(&beats);
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(output.status.is_none(), "{output:?}");
    assert!(
        output.stdout.contains("written before the wait"),
        "{output:?}"
    );
    assert_eq!(
        beaten,
        beats_in(&beats),
        "the child has ended once spawned_output_within returns"
    );
    assert!(
        elapsed < bound + child::REAPED_WITHIN + child::OUTPUT_DRAINS_WITHIN,
        "the child outlived its bound by {:?}",
        elapsed - bound
    );
}

/// `output_within` keeps at most `CAPTURED_BYTES_AT_MOST` of a child's stdout and reads on past it,
/// so a child writing twice as much still ends by itself.
#[test]
fn a_child_writing_past_the_capture_keeps_its_first_bytes() {
    let output = child::output_within(
        waiting_child("first").env(
            CHILD_BYTES_VAR,
            (2 * child::CAPTURED_BYTES_AT_MOST).to_string(),
        ),
        CHILD_STARTS_WITHIN,
    );

    assert!(
        output.status.is_some_and(|status| status.success()),
        "{:?}",
        output.status
    );
    assert!(
        output.stdout.contains("first\nxxx"),
        "{:?}",
        &output.stdout[..64]
    );
    assert_eq!(output.stdout.len(), child::CAPTURED_BYTES_AT_MOST);
}

/// `output_within` answers the status and output of a child that ends within its bound.
#[test]
fn a_child_within_its_bound_answers_its_status_and_output() {
    let mut command = waiting_child("unused");
    command.env_remove(CHILD_LINE_VAR);

    let output = child::output_within(&mut command, CHILD_STARTS_WITHIN);

    assert!(
        output.status.is_some_and(|status| status.success()),
        "{output:?}"
    );
    assert!(output.stdout.contains("1 passed"), "{output:?}");
}
