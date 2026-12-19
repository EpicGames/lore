// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! SWFS fetches a directory's small files ahead of their first read, and asks the mount for them
//! as a batch of reads (`read_files`): that it asks, given how the mount sets SWFS up, and that
//! each file then holds its own content.
//!
//! Mounting needs the `EpicVFS` driver running, and hangs without it, so a machine without the
//! driver sets `LORE_TEST_NO_SWFS`, which skips the test, as `-m "not swfs"` does the smoke
//! tests. The test runs on Windows x86-64 only.
//!
//! A process of its own, as the mount fixture initializes the process-wide mount manager.
#![cfg(all(windows, target_arch = "x86_64"))]

use swfs_mount_fixture::RevisionFile;
use swfs_mount_fixture::first_read_setting_off_a_batch;
use swfs_mount_fixture::read_through_mount;
use swfs_mount_fixture::with_mount_serving;

use crate::swfs_mount_fixture;

/// The files of the one directory the revision holds: enough that SWFS fetches them ahead.
const FILES: usize = 24;

fn file_name(index: usize) -> String {
    format!("file{index:02}.txt")
}

fn file_content(index: usize) -> Vec<u8> {
    format!("contents of file {index}").into_bytes()
}

#[tokio::test(flavor = "multi_thread")]
#[serial_test::serial(swfs_mount)]
async fn the_first_read_in_a_directory_has_swfs_ask_for_its_other_files_as_a_batch() {
    lore_base::own_process!();
    let files = (0..FILES)
        .map(|index| RevisionFile {
            path: format!("dir/{}", file_name(index)),
            content: file_content(index),
            stored: true,
        })
        .collect();
    with_mount_serving("read-batches", files, async |served| {
        assert_eq!(served.callbacks().read_batches(), 0);
        let directory = served.mount_path.join("dir");

        // The batch asks for every other file of the directory: each of its reads counts as a
        // read, and nothing else has read them.
        let first =
            first_read_setting_off_a_batch(served, directory.join(file_name(0)), FILES).await;

        assert_eq!(first, file_content(0));
        for index in 0..FILES {
            assert_eq!(
                read_through_mount(directory.join(file_name(index)))
                    .await
                    .expect("reading through the mount"),
                file_content(index),
                "{} read as another file's content",
                file_name(index)
            );
        }
    })
    .await;
}
