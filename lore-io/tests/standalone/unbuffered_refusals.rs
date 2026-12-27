// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A process of its own: the unbuffered refusals a test arms hold for the whole process, and a
//! test here holds their list. On Windows alone, where a write is unbuffered.
#![cfg(target_family = "windows")]

use std::time::Duration;

use bytes::Bytes;
use lore_base::test_util::TempDir;
use lore_io::IoDriver;
use lore_io::unbuffered::test_util::hold_refusals;

/// An unbuffered whole-file write in a process that refuses nothing doesn't wait for the list of
/// refusals: it ends while a test holds it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unbuffered_write_of_a_process_that_refuses_nothing_takes_no_lock() {
    lore_base::own_process!();
    let dir = TempDir::new("lore-io-unbuffered-unrefused-");
    let path = dir.child("file");
    let _held = hold_refusals();

    let written = tokio::time::timeout(
        Duration::from_secs(30),
        IoDriver::global().write_file_bytes_unbuffered(&path, Bytes::from(vec![7; 5000]), false),
    )
    .await
    .expect("the write ends while the refusals are held")
    .expect("write the file");

    assert!(written.1, "the write is unbuffered");
}
