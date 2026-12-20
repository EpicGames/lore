// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The files a run leaves behind: the wall time of each binary, which orders the next run, and
//! the report of the run.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use crate::libtest::Counts;

/// The wall time in seconds of each binary, by key, as `durations.tsv` holds them: one line per
/// binary, `<key>\t<seconds>`. Lines that don't parse are skipped.
pub fn parse_durations(text: &str) -> BTreeMap<String, f64> {
    text.lines()
        .filter_map(|line| {
            let (key, seconds) = line.split_once('\t')?;
            Some((key.to_owned(), seconds.trim().parse().ok()?))
        })
        .collect()
}

/// The durations of `previous` with those measured in this run in place of theirs, so a run of
/// some binaries keeps the times of the others.
pub fn merge_durations(
    mut previous: BTreeMap<String, f64>,
    measured: &[(String, f64)],
) -> BTreeMap<String, f64> {
    for (key, seconds) in measured {
        previous.insert(key.clone(), *seconds);
    }
    previous
}

/// The text of `durations.tsv` for `durations`.
pub fn format_durations(durations: &BTreeMap<String, f64>) -> String {
    durations
        .iter()
        .map(|(key, seconds)| format!("{key}\t{seconds:.3}\n"))
        .collect()
}

/// The durations in the file at `path`, or none when it doesn't exist or can't be read.
pub fn read_durations(path: &Path) -> BTreeMap<String, f64> {
    fs::read_to_string(path).map_or_else(|_| BTreeMap::new(), |text| parse_durations(&text))
}

/// Writes `contents` to `path` through a temporary file beside it, so a reader sees the old
/// file or the new one, never part of one.
pub fn write_replacing(path: &Path, contents: &str) -> io::Result<()> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    fs::write(&temporary, contents)?;
    fs::rename(&temporary, path)
}

/// One binary's line in the report of a run.
#[derive(Debug, Clone, PartialEq)]
pub struct ReportRow {
    pub key: String,
    pub exe: String,
    /// The test threads it ran with, 0 when it did not run.
    pub threads: usize,
    pub seconds: f64,
    /// How it ended: `ok`, `exit code <n>`, `killed by signal <n>` on Unix, why it could not
    /// start or be waited for, `skipped` when it listed no test, or `not started`.
    pub status: String,
    /// The counts its output reported, when it reported them.
    pub counts: Option<Counts>,
}

/// The text of the report of a run: a header line, then one tab-separated line per binary.
/// Counts the output didn't report are empty.
pub fn format_report(rows: &[ReportRow]) -> String {
    let mut text =
        String::from("key\texe\tthreads\twall_seconds\tstatus\tpassed\tfailed\tignored\n");
    for row in rows {
        let counts = row.counts.map_or_else(
            || "\t\t".to_owned(),
            |counts| format!("{}\t{}\t{}", counts.passed, counts.failed, counts.ignored),
        );
        text.push_str(&format!(
            "{}\t{}\t{}\t{:.3}\t{}\t{counts}\n",
            row.key, row.exe, row.threads, row.seconds, row.status
        ));
    }
    text
}
