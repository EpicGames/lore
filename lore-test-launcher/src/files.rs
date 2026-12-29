// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The files a run leaves behind: the wall time of each binary, which orders the next run, its
//! run profile, which shares out the next run's threads, and the report of the run; and the copy of
//! the wall times and the run profiles outside the target directory.

use std::collections::BTreeMap;
use std::collections::hash_map::RandomState;
use std::ffi::OsString;
use std::fs;
use std::hash::BuildHasher;
use std::hash::Hasher;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use crate::libtest::Counts;
use crate::libtest::RunTimes;
use crate::schedule::Cap;
use crate::schedule::RunProfile;

/// The variable that names the directory of the copies of the times ([`shared_times_root`]).
pub const TIMES_DIR_VAR: &str = "LORE_TEST_LAUNCHER_TIMES_DIR";

const DURATIONS_FILE: &str = "durations.tsv";
const PROFILES_FILE: &str = "profile.tsv";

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

/// The text of `durations.tsv` for `durations`.
pub fn format_durations(durations: &BTreeMap<String, f64>) -> String {
    durations
        .iter()
        .map(|(key, seconds)| format!("{key}\t{seconds:.3}\n"))
        .collect()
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

/// What the runs before measured of each binary, by key: what the next run schedules by.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Times {
    /// The wall times in seconds, as `durations.tsv` holds them.
    pub durations: BTreeMap<String, f64>,
    /// The run profiles, as `profile.tsv` holds them.
    pub profiles: BTreeMap<String, RunProfile>,
}

impl Times {
    /// The times in the files of the directory `dir`, none from a file that doesn't exist or can't
    /// be read.
    pub fn read(dir: &Path) -> Times {
        Times {
            durations: read_parsed(&dir.join(DURATIONS_FILE), parse_durations),
            profiles: read_parsed(&dir.join(PROFILES_FILE), parse_profiles),
        }
    }

    /// These times with those of `newer` in place of theirs, so that the binaries `newer` doesn't
    /// hold keep theirs.
    pub fn updated_with(mut self, newer: Times) -> Times {
        self.durations.extend(newer.durations);
        self.profiles.extend(newer.profiles);
        self
    }

    /// Writes the times to the files of the directory `dir`, each through [`write_replacing`], and
    /// reports a file it can't write.
    pub fn write(&self, dir: &Path) {
        write_or_report(
            &dir.join(DURATIONS_FILE),
            &format_durations(&self.durations),
        );
        write_or_report(&dir.join(PROFILES_FILE), &format_profiles(&self.profiles));
    }
}

/// The directory of the copies of the times outside the target directories, or `None` for no copy,
/// from the environment variables `variable` gives by name, where an empty one counts as unset:
/// `LORE_TEST_LAUNCHER_TIMES_DIR`; none where `CI` is set, since a CI job keeps the times itself;
/// else `lore-test-launcher` in the user's cache directory, `LOCALAPPDATA` on Windows,
/// `Library/Caches` in `HOME` on macOS, and elsewhere `XDG_CACHE_HOME`, where it is an absolute
/// path, or `.cache` in `HOME`.
pub fn shared_times_root(variable: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let path = |name: &str| {
        variable(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    if let Some(root) = path(TIMES_DIR_VAR) {
        return Some(root);
    }
    if path("CI").is_some() {
        return None;
    }
    let cache = if cfg!(windows) {
        path("LOCALAPPDATA")
    } else if cfg!(target_os = "macos") {
        path("HOME").map(|home| home.join("Library").join("Caches"))
    } else {
        path("XDG_CACHE_HOME")
            .filter(|cache| cache.is_absolute())
            .or_else(|| path("HOME").map(|home| home.join(".cache")))
    };
    cache.map(|cache| cache.join("lore-test-launcher"))
}

/// The values `parse` takes from the text of the file at `path`, or none when it doesn't exist or
/// can't be read.
fn read_parsed<V>(
    path: &Path,
    parse: impl FnOnce(&str) -> BTreeMap<String, V>,
) -> BTreeMap<String, V> {
    fs::read_to_string(path).map_or_else(|_| BTreeMap::new(), |text| parse(&text))
}

/// Writes `contents` to `path` through a temporary file beside it, whose name is random, so a reader
/// sees the old file or the new one, never part of one, also while several runs write it at once.
pub fn write_replacing(path: &Path, contents: &str) -> io::Result<()> {
    let random = RandomState::new().build_hasher().finish();
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".{random:016x}.tmp"));
    let written = fs::write(&temporary, contents).and_then(|()| fs::rename(&temporary, path));
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// Writes `contents` to `path` with [`write_replacing`], and reports a failure on standard error.
pub fn write_or_report(path: &Path, contents: &str) {
    if let Err(err) = write_replacing(path, contents) {
        eprintln!("lore-test-launcher: cannot write {}: {err}", path.display());
    }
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
