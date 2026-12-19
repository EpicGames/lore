// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A read the mount can't answer fails the application's read, rather than giving it bytes the
//! revision doesn't hold: for a file read alone, for a file of several of SWFS's blocks, and for
//! a file SWFS fetches ahead in a batch (`read_files`). The same read succeeds once the mount can
//! answer it, so SWFS kept nothing of the failed one.
//!
//! Mounting needs the `EpicVFS` driver running, and hangs without it, so a machine without the
//! driver sets `LORE_TEST_NO_SWFS`, which skips the test, as `-m "not swfs"` does the smoke
//! tests. The test runs on Windows x86-64 only.
//!
//! A process of its own, as the mount fixture initializes the process-wide mount manager.
#![cfg(all(windows, target_arch = "x86_64"))]

use std::path::Path;
use std::path::PathBuf;

use lore_base::types::FRAGMENT_SIZE_THRESHOLD;
use swfs_mount_fixture::RevisionFile;
use swfs_mount_fixture::Served;
use swfs_mount_fixture::first_read_setting_off_a_batch;
use swfs_mount_fixture::read_through_mount;
use swfs_mount_fixture::store;
use swfs_mount_fixture::with_mount_serving;

use crate::swfs_mount_fixture;

/// The files of the directory `batch/files`: enough that SWFS fetches them ahead.
const BATCH_FILES: usize = 24;

/// The file of `batch/files` whose content the store lacks.
const BATCH_MISSING: usize = 7;

/// The size of the file `large/files/missing.bin`: the most one fragment holds, which is several
/// of the 64 KiB blocks SWFS keeps a file's bytes in, where the other files fill part of one.
const LARGE_SIZE: usize = FRAGMENT_SIZE_THRESHOLD;

/// What `alone/files/missing.txt` holds.
const ALONE_CONTENT: &[u8] = b"the content of a file read alone";

fn batch_file_name(index: usize) -> String {
    format!("file{index:02}.txt")
}

fn batch_file_content(index: usize) -> Vec<u8> {
    format!("contents of file {index}").into_bytes()
}

/// Content with no zero byte, so a read that zeros gave in place of it shows.
fn large_content() -> Vec<u8> {
    (0..LARGE_SIZE).map(|at| (at % 251) as u8 + 1).collect()
}

/// The files of a revision whose store lacks the content of `alone/files/missing.txt`, of
/// `large/files/missing.bin` and of file [`BATCH_MISSING`] of the [`BATCH_FILES`] in
/// `batch/files`, and holds the content of the others there.
///
/// Each case's files are in a directory with a parent of its own, so that SWFS, which on a first
/// read in a directory may fetch ahead the files of the directories beside it, asks for the files
/// of one case only in that case.
fn files_lacking_content() -> Vec<RevisionFile> {
    let mut files = vec![
        RevisionFile {
            path: "alone/files/missing.txt".to_string(),
            content: ALONE_CONTENT.to_vec(),
            stored: false,
        },
        RevisionFile {
            path: "large/files/missing.bin".to_string(),
            content: large_content(),
            stored: false,
        },
    ];
    files.extend((0..BATCH_FILES).map(|index| RevisionFile {
        path: format!("batch/files/{}", batch_file_name(index)),
        content: batch_file_content(index),
        stored: index != BATCH_MISSING,
    }));
    files
}

/// The size the mount reports for the file at `path`.
async fn size_through_mount(path: PathBuf) -> u64 {
    // On tokio's blocking pool, as `read_through_mount` is: the call waits on the mount.
    #[allow(clippy::disallowed_methods)]
    tokio::task::spawn_blocking(move || std::fs::metadata(&path).expect("the metadata").len())
        .await
        .expect("the metadata")
}

/// Reads the file at `path`, whose content the store lacks, twice: each read asks the mount and
/// fails, the second showing that SWFS kept nothing of the first, neither as the file's content
/// nor as its failure.
async fn assert_reads_fail(served: &Served, path: &Path) {
    let callbacks = served.callbacks();
    for attempt in 1..=2 {
        let before = callbacks.mark();
        match read_through_mount(path.to_path_buf()).await {
            Err(error) => {
                eprintln!("read {attempt} of {}: {error:?}", path.display());
                assert!(
                    callbacks.since(before).read_file >= 1,
                    "read {attempt} of {} failed without asking the mount",
                    path.display()
                );
            }
            Ok(read) => panic!(
                "read {attempt} of {}, whose content the mount can't read, gave {} bytes, {} \
                 of them zero",
                path.display(),
                read.len(),
                read.iter().filter(|byte| **byte == 0).count()
            ),
        }
    }
}

/// A file read alone fails to read, keeps its size, and reads as its content once the store
/// holds it.
async fn a_file_read_alone(served: &Served) {
    let alone = served
        .mount_path
        .join("alone")
        .join("files")
        .join("missing.txt");
    assert_reads_fail(served, &alone).await;
    assert_eq!(
        size_through_mount(alone.clone()).await,
        ALONE_CONTENT.len() as u64,
        "a failed read leaves the file's size"
    );
    store(&served.repository, ALONE_CONTENT).await;
    assert_eq!(
        read_through_mount(alone).await.expect("the read"),
        ALONE_CONTENT
    );
}

/// A file of several of SWFS's blocks fails to read, and reads as its content once the store
/// holds it.
async fn a_file_of_several_blocks(served: &Served) {
    let large = served
        .mount_path
        .join("large")
        .join("files")
        .join("missing.bin");
    assert_reads_fail(served, &large).await;
    let content = large_content();
    store(&served.repository, &content).await;
    assert!(
        read_through_mount(large).await.expect("the read") == content,
        "the large file reads as its content once the store holds it"
    );
}

/// A file in a directory SWFS fetches ahead fails to read, the directory's other files read as
/// their own content, and the file reads as its content once the store holds it.
///
/// That SWFS asked for the file in a batch is taken from the counts alone: it asked for a batch,
/// and for every file of the directory, before the test read any but the first.
async fn a_file_fetched_ahead(served: &Served) {
    let batch = served.mount_path.join("batch").join("files");
    assert_eq!(
        first_read_setting_off_a_batch(served, batch.join(batch_file_name(0)), BATCH_FILES).await,
        batch_file_content(0)
    );
    let missing = batch.join(batch_file_name(BATCH_MISSING));
    assert_reads_fail(served, &missing).await;
    for index in (0..BATCH_FILES).filter(|index| *index != BATCH_MISSING) {
        assert_eq!(
            read_through_mount(batch.join(batch_file_name(index)))
                .await
                .expect("the read"),
            batch_file_content(index),
            "{} of the batch with a failed read",
            batch_file_name(index)
        );
    }
    store(&served.repository, &batch_file_content(BATCH_MISSING)).await;
    assert_eq!(
        read_through_mount(missing).await.expect("the read"),
        batch_file_content(BATCH_MISSING)
    );
}

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(swfs_mount)]
async fn a_read_the_mount_cant_answer_fails_and_succeeds_once_it_can() {
    lore_base::own_process!();
    with_mount_serving("read-errors", files_lacking_content(), async |served| {
        a_file_read_alone(served).await;
        a_file_of_several_blocks(served).await;
        a_file_fetched_ahead(served).await;
    })
    .await;
}
