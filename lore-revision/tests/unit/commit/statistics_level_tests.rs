// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use lore_base::runtime::LORE_CONTEXT;
use lore_revision::commit::*;
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::relay::EventDispatcher;

/// Run `body` under an execution context asking for `stats`.
async fn at_statistics_level<T>(stats: u32, body: impl Future<Output = T>) -> T {
    let globals = LoreGlobalArgs {
        stats,
        ..Default::default()
    };
    let execution = Arc::new(ExecutionContext::new_client(
        globals,
        EventDispatcher::no_dispatch(),
    ));
    LORE_CONTEXT.scope(execution, body).await
}

/// Statistics level zero reports nothing, so it keeps nothing beyond what a
/// progress event reads: the content read off disk, which it reports as the
/// bytes transferred.
#[tokio::test]
async fn a_count_is_kept_only_where_something_reports_it() {
    for (level, kept) in [(0, 0), (1, 1)] {
        let files = at_statistics_level(level, async {
            let stats = CommitStats::new();
            stats.file_read(4096);
            stats.record_file_action(0, 4096);
            stats.file_stats()
        })
        .await;

        assert_eq!(files.files, kept, "level {level}");
        assert_eq!(files.files_read, kept, "level {level}");
        assert_eq!(files.file_bytes, kept * 4096, "level {level}");
        assert_eq!(files.bytes_transferred, 4096, "level {level}");
    }
}

/// The fewest progress snapshots that read a counted file
/// [`a_progress_snapshot_never_reads_a_count_ahead_of_its_total`] takes.
const SNAPSHOTS_MINIMUM: u64 = 100_000;

/// The fewest files, each with a directory, that
/// [`a_progress_snapshot_never_reads_a_count_ahead_of_its_total`] counts after its first snapshot
/// that reads a counted file.
const FILES_COUNTED_MINIMUM: u64 = 10_000;

/// How long [`a_progress_snapshot_never_reads_a_count_ahead_of_its_total`] waits for its
/// minimums before it fails.
const MINIMUMS_DEADLINE: Duration = Duration::from_secs(60);

/// A progress snapshot taken while directories and files are counted never reads a count ahead
/// of its total. The snapshots go on until [`SNAPSHOTS_MINIMUM`] of them have read a counted file
/// and [`FILES_COUNTED_MINIMUM`] files have been counted since the first of those, and the test
/// fails if that takes longer than [`MINIMUMS_DEADLINE`].
#[test]
fn a_progress_snapshot_never_reads_a_count_ahead_of_its_total() {
    let stats = CommitStats::new();
    let stop = Arc::new(AtomicBool::new(false));
    let counter = std::thread::spawn({
        let (stats, stop) = (stats.clone(), stop.clone());
        move || {
            while !stop.load(Ordering::Relaxed) {
                stats.count_directory();
                stats.count_file();
            }
        }
    });
    let deadline = Instant::now() + MINIMUMS_DEADLINE;
    let mut snapshots_of_files = 0;
    let mut first_file_count = None;
    let snapshot = loop {
        let snapshot = LoreRevisionCommitCountData::new(stats.clone());
        if snapshot.directory_count > snapshot.directory_total
            || snapshot.file_count > snapshot.file_total
        {
            break snapshot;
        }
        if snapshot.file_count > 0 {
            snapshots_of_files += 1;
            let first = *first_file_count.get_or_insert(snapshot.file_count);
            if snapshots_of_files >= SNAPSHOTS_MINIMUM
                && snapshot.file_count - first >= FILES_COUNTED_MINIMUM
            {
                break snapshot;
            }
        }
        if Instant::now() >= deadline {
            break snapshot;
        }
    };
    stop.store(true, Ordering::Relaxed);
    counter.join().expect("the counter thread");
    assert!(
        snapshot.directory_count <= snapshot.directory_total,
        "{} directories counted of {}",
        snapshot.directory_count,
        snapshot.directory_total
    );
    assert!(
        snapshot.file_count <= snapshot.file_total,
        "{} files counted of {}",
        snapshot.file_count,
        snapshot.file_total
    );
    let files_counted = snapshot.file_count - first_file_count.unwrap_or(snapshot.file_count);
    assert!(
        snapshots_of_files >= SNAPSHOTS_MINIMUM && files_counted >= FILES_COUNTED_MINIMUM,
        "{snapshots_of_files} snapshots read a counted file and {files_counted} files were \
         counted after the first of them in {MINIMUMS_DEADLINE:?}"
    );
}
