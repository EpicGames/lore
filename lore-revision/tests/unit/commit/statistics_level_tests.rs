// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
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

/// The most writer and reader pairs [`a_progress_snapshot_never_reads_a_count_ahead_of_its_total`]
/// runs at once: one pair for every two processors, up to this many.
const PAIRS_MAXIMUM: usize = 8;

/// The statistics each pair takes in turn, one per trial, so that its trials meet the counters at
/// many addresses.
const STATISTICS_PER_PAIR: usize = 64;

/// The directories, each with a file, that a trial's writer counts.
const COUNTS_PER_TRIAL: u64 = 1000;

/// How long the pairs start new trials. On a processor that orders stores and loads as x86-64
/// does, only an increment out of order shows, and the first trials show it. Elsewhere a missing
/// release or acquire shows only rarely, so the pairs run trials for longer.
const TRIALS_BUDGET: Duration = if cfg!(target_arch = "x86_64") {
    Duration::from_millis(100)
} else {
    Duration::from_secs(2)
};

/// Snapshots between two checks that a trial's writer is still running.
const SNAPSHOTS_PER_WRITER_CHECK: u64 = 1024;

/// The fewest snapshots each pair takes while a trial's writer has counted some of its files but
/// not all of them, where more than one processor lets the writer and the reader overlap.
const IN_FLIGHT_SNAPSHOTS_MINIMUM: u64 = 1000;

/// How long past [`TRIALS_BUDGET`] a pair goes on with trials to take
/// [`IN_FLIGHT_SNAPSHOTS_MINIMUM`] snapshots in flight before the test fails.
const IN_FLIGHT_DEADLINE: Duration = Duration::from_secs(60);

/// A progress snapshot taken while directories and files are counted never reads a count ahead
/// of its total. Up to [`PAIRS_MAXIMUM`] pairs of a writer and a reader run trials for
/// [`TRIALS_BUDGET`], each pair at least one ([`snapshot_trials`]). The test fails if any pair's
/// reader took a snapshot that read a count ahead of its total, if a trial ended with counts or
/// totals other than those it counted, if a pair's writer ended before it finished a trial, or if,
/// on more than one processor, a pair took fewer than [`IN_FLIGHT_SNAPSHOTS_MINIMUM`] snapshots
/// while a writer was counting.
#[test]
fn a_progress_snapshot_never_reads_a_count_ahead_of_its_total() {
    let processors = std::thread::available_parallelism().map_or(1, |processors| processors.get());
    let pairs = (processors / 2).clamp(1, PAIRS_MAXIMUM);
    let in_flight_minimum = if processors > 1 {
        IN_FLIGHT_SNAPSHOTS_MINIMUM
    } else {
        0
    };
    let started = Instant::now();
    let others: Vec<_> = (1..pairs)
        .map(|pair| std::thread::spawn(move || snapshot_trials(pair, started, in_flight_minimum)))
        .collect();
    let mut outcomes = vec![snapshot_trials(0, started, in_flight_minimum)];
    outcomes.extend(others.into_iter().map(|other| {
        other
            .join()
            .unwrap_or_else(|_| Err("a reader thread panicked".to_owned()))
    }));
    let failures: Vec<String> = outcomes.into_iter().filter_map(Result::err).collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Runs the trials of `pair`, at least one and then more until [`TRIALS_BUDGET`] has passed since
/// `started` and `in_flight_minimum` snapshots were taken in flight. In each, a writer thread
/// ([`count_trials`]) counts [`COUNTS_PER_TRIAL`] directories and files into the next of
/// [`STATISTICS_PER_PAIR`] statistics, starting when this thread starts the trial, while this
/// thread snapshots them ([`snapshot_trial`]). Returns the first trial's error, or an error for
/// too few snapshots in flight by [`IN_FLIGHT_DEADLINE`] past the budget.
fn snapshot_trials(pair: usize, started: Instant, in_flight_minimum: u64) -> Result<(), String> {
    let statistics: Arc<Vec<Arc<CommitStats>>> = Arc::new(
        (0..STATISTICS_PER_PAIR)
            .map(|_| CommitStats::new())
            .collect(),
    );
    let started_trial = Arc::new(AtomicU64::new(0));
    let finished_trial = Arc::new(AtomicU64::new(0));
    let writer = std::thread::spawn({
        let (statistics, started_trial, finished_trial) = (
            statistics.clone(),
            started_trial.clone(),
            finished_trial.clone(),
        );
        move || count_trials(&statistics, &started_trial, &finished_trial)
    });
    let mut counted = [0u64; STATISTICS_PER_PAIR];
    let mut in_flight = 0u64;
    let mut trial = 0u64;
    let outcome = loop {
        trial += 1;
        let slot = trial as usize % STATISTICS_PER_PAIR;
        started_trial.store(trial, Ordering::Release);
        match snapshot_trial(
            pair,
            trial,
            &statistics[slot],
            counted[slot],
            &finished_trial,
            &writer,
        ) {
            Ok(taken) => in_flight += taken,
            Err(error) => break Err(error),
        }
        counted[slot] += COUNTS_PER_TRIAL;
        let elapsed = started.elapsed();
        if elapsed >= TRIALS_BUDGET && in_flight >= in_flight_minimum {
            break Ok(());
        }
        if elapsed >= TRIALS_BUDGET + IN_FLIGHT_DEADLINE {
            break Err(format!(
                "pair {pair}: {in_flight} snapshots taken while a writer was counting, in \
                 {elapsed:?}"
            ));
        }
    };
    started_trial.store(u64::MAX, Ordering::Release);
    match writer.join() {
        Ok(()) => outcome,
        Err(panic) => outcome.and(Err(format!(
            "pair {pair}: the writer thread panicked: {}",
            panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or("with no message")
        ))),
    }
}

/// Snapshots `stats` while `writer` counts trial `trial` of `pair` from `before` to
/// [`COUNTS_PER_TRIAL`] more, until `finished_trial` holds the trial. Returns how many snapshots
/// read a file count between the two, or an error for a snapshot that read a count ahead of its
/// total, a trial that ended with counts or totals other than those it counted, or a writer that
/// ended before it finished the trial.
fn snapshot_trial(
    pair: usize,
    trial: u64,
    stats: &Arc<CommitStats>,
    before: u64,
    finished_trial: &AtomicU64,
    writer: &std::thread::JoinHandle<()>,
) -> Result<u64, String> {
    let after = before + COUNTS_PER_TRIAL;
    let mut in_flight = 0u64;
    let mut snapshots = 0u64;
    loop {
        let finished = finished_trial.load(Ordering::Acquire) == trial;
        let snapshot = LoreRevisionCommitCountData::new(stats.clone());
        if snapshot.directory_count > snapshot.directory_total
            || snapshot.file_count > snapshot.file_total
        {
            return Err(format!(
                "pair {pair}, trial {trial}: {}",
                counts_read(&snapshot)
            ));
        }
        if finished {
            if [
                snapshot.directory_count,
                snapshot.directory_total,
                snapshot.file_count,
                snapshot.file_total,
            ] != [after; 4]
            {
                return Err(format!(
                    "pair {pair}, trial {trial}: {} at its end, {after} of each expected",
                    counts_read(&snapshot)
                ));
            }
            return Ok(in_flight);
        }
        if snapshot.file_count > before && snapshot.file_count < after {
            in_flight += 1;
        }
        snapshots += 1;
        if snapshots.is_multiple_of(SNAPSHOTS_PER_WRITER_CHECK) && writer.is_finished() {
            return Err(format!(
                "pair {pair}, trial {trial}: the writer ended before it finished the trial"
            ));
        }
    }
}

/// The counts and totals `snapshot` read, for a failure message.
fn counts_read(snapshot: &LoreRevisionCommitCountData) -> String {
    format!(
        "{} directories counted of {}, {} files counted of {}",
        snapshot.directory_count,
        snapshot.directory_total,
        snapshot.file_count,
        snapshot.file_total
    )
}

/// Counts the trials [`snapshot_trials`] starts, until it stores `u64::MAX` in `started_trial`:
/// [`COUNTS_PER_TRIAL`] directories and files into the statistics of each trial, then the trial in
/// `finished_trial`.
fn count_trials(
    statistics: &[Arc<CommitStats>],
    started_trial: &AtomicU64,
    finished_trial: &AtomicU64,
) {
    let mut last = 0;
    loop {
        let trial = loop {
            let trial = started_trial.load(Ordering::Acquire);
            if trial != last {
                break trial;
            }
            std::hint::spin_loop();
        };
        if trial == u64::MAX {
            return;
        }
        last = trial;
        let stats = &statistics[trial as usize % statistics.len()];
        for _ in 0..COUNTS_PER_TRIAL {
            stats.count_directory();
            stats.count_file();
        }
        finished_trial.store(trial, Ordering::Release);
    }
}
