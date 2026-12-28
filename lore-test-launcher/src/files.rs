// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The files a run leaves behind: the wall time of each binary, which orders the next run, its
//! run profile, which shares out the next run's threads, and the report of the run.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use crate::libtest::Counts;
use crate::libtest::RunTimes;
use crate::schedule::Cap;
use crate::schedule::RunProfile;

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

/// The values of `previous` with those measured in this run in place of theirs, so a run of
/// some binaries keeps the values of the others.
pub fn merge_measured<V: Copy>(
    mut previous: BTreeMap<String, V>,
    measured: &[(String, V)],
) -> BTreeMap<String, V> {
    for (key, value) in measured {
        previous.insert(key.clone(), *value);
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
    read_parsed(path, parse_durations)
}

/// The run profile of each binary, by key, as `profile.tsv` holds them: one line per binary,
/// `<key>\t<threads>\t<wall>\t<busy>\t<tail>\t<long>\t<spread>\t<tests>\t<cap threads>\t`
/// `<cap runs>`, with 0 runs for no cap ([`RunProfile`]). Lines that don't parse are skipped.
pub fn parse_profiles(text: &str) -> BTreeMap<String, RunProfile> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let key = fields.next()?;
            let threads = fields.next()?.parse().ok()?;
            let wall = fields.next()?.parse().ok()?;
            let busy = fields.next()?.parse().ok()?;
            let tail = fields.next()?.parse().ok()?;
            let long = fields.next()?.parse().ok()?;
            let spread = fields.next()?.parse().ok()?;
            let tests = fields.next()?.parse().ok()?;
            let cap_threads = fields.next()?.parse().ok()?;
            let cap_runs: usize = fields.next()?.trim().parse().ok()?;
            Some((
                key.to_owned(),
                RunProfile {
                    threads,
                    wall,
                    times: RunTimes {
                        busy,
                        tail,
                        long,
                        spread,
                    },
                    tests,
                    cap: (cap_runs > 0).then_some(Cap {
                        threads: cap_threads,
                        runs: cap_runs,
                    }),
                },
            ))
        })
        .collect()
}

/// The text of `profile.tsv` for `profiles`.
pub fn format_profiles(profiles: &BTreeMap<String, RunProfile>) -> String {
    profiles
        .iter()
        .map(|(key, profile)| {
            format!(
                "{key}\t{}\t{:.3}\t{:.3}\t{:.3}\t{}\t{:.3}\t{}\t{}\t{}\n",
                profile.threads,
                profile.wall,
                profile.times.busy,
                profile.times.tail,
                profile.times.long,
                profile.times.spread,
                profile.tests,
                profile.cap.map_or(0, |cap| cap.threads),
                profile.cap.map_or(0, |cap| cap.runs),
            )
        })
        .collect()
}

/// The run profiles in the file at `path`, or none when it doesn't exist or can't be read.
pub fn read_profiles(path: &Path) -> BTreeMap<String, RunProfile> {
    read_parsed(path, parse_profiles)
}

/// The values `parse` takes from the text of the file at `path`, or none when it doesn't exist or
/// can't be read.
fn read_parsed<V>(
    path: &Path,
    parse: impl FnOnce(&str) -> BTreeMap<String, V>,
) -> BTreeMap<String, V> {
    fs::read_to_string(path).map_or_else(|_| BTreeMap::new(), |text| parse(&text))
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
