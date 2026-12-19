// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! Timing for the filter's query entry points, and what one costs to build and
//! to hold.
//!
//! Written against `add_exclusion`, `add_inclusion`, `len`, the `excludes`
//! family, `parent_exclusion_states` and `child_excludes_tree` alone, whose
//! signatures do not move, so the same file compiles on a revision either side
//! of a change to the filter's internals and the numbers are comparable across
//! it.
//!
//! Run with:
//!     `cargo test -p lore-revision --release --test standalone -- filter_bench:: --ignored --nocapture --test-threads=1`
//!
//! Serialized, because these contend with each other. Compare two revisions by
//! interleaving their binaries rep by rep rather than running each in a block,
//! and read both the minimum and the median of a dozen or more reps: a block
//! absorbs machine drift, and where the two statistics disagree in sign there is
//! no difference to report.
//!
//! Run with `LORE_ALLOCATOR=system` and the `scripts/allocations/allocount.c`
//! interposer preloaded, as `path_allocations` describes, and the build
//! report adds the allocations and the heap bytes one filter holds.
//!
//! [`FilterInstance`]'s footprint moves these numbers by several percent on its
//! own, in either direction. A change to its size therefore needs a control that
//! changes only the size -- a dead field of the same width -- before a delta is
//! read as the cost of work.
//!
//! A process of its own, as it reports timings and allocation counts, which other tests running in
//! the process would distort.

use std::time::Instant;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
use lore_base::test_util::allocations;
use lore_revision::filter::Filter;
use lore_revision::filter::FilterMode;
use lore_revision::filter::FilterStates;
use lore_revision::util::path::RelativePath;
use workload::probe_paths;
use workload::rules;
use workload::target_list;

use crate::filter_workload as workload;

/// The filter as a repository holds one: rules in the ignore slot, view empty.
fn build() -> Filter {
    build_from(&rules())
}

/// A filter holding `rules` in one slot.
///
/// Which slot is irrelevant to what a filter costs to build or to hold; the
/// ignore slot is the one a repository fills from a `.loreignore`.
fn build_from(rules: &[String]) -> Filter {
    let mut filter = Filter::default();
    for rule in rules {
        match rule.strip_prefix('!') {
            Some(rest) => filter.ignore.add_inclusion(rest).expect("inclusion"),
            None => filter.ignore.add_exclusion(rule).expect("exclusion"),
        }
    }
    filter
}

/// The filter `filter_from_source_changes` synthesizes from a diff: one blanket
/// exclusion, then one re-inclusion per changed path, up to
/// `SOURCE_FILTER_THRESHOLD` = 10,000 of them.
///
/// The shape that decides whether filter construction can be afforded per diff,
/// and the one where a per-line cost is multiplied by the most. Each path rule
/// also emits the subtree companion `add_inclusion` generates, so the line count
/// comes out at roughly twice the rule count.
fn synthesized_rules(paths: usize) -> Vec<String> {
    let mut out = vec!["**".to_owned()];
    out.extend(
        target_list(paths / 50, 50)
            .into_iter()
            .map(|path| format!("!{path}")),
    );
    out
}

/// One blanket exclusion, then `paths` re-inclusions of files in one directory,
/// sorted or, with `shuffled`, scrambled, as an unsorted authored list gives.
///
/// The shape that makes one node of a component index as wide as a filter can,
/// which is what adding a rule costs most at.
fn wide_rules(paths: usize, shuffled: bool) -> Vec<String> {
    let mut out = vec!["**".to_owned()];
    out.extend((0..paths).map(|index| {
        let file = authored(index, paths, shuffled);
        format!("!/Engine/Source/File{file:05}.cpp")
    }));
    out
}

/// One blanket exclusion, then `paths` re-inclusions of directories below a
/// wildcard component, told apart by the component after it, sorted or, with
/// `shuffled`, scrambled.
///
/// The shape whose lines a line index lists by a later component of text rather
/// than by their leading components, all at one node.
fn keyed_rules(paths: usize, shuffled: bool) -> Vec<String> {
    let mut out = vec!["**".to_owned()];
    out.extend((0..paths).map(|index| {
        let module = authored(index, paths, shuffled);
        format!("!/Game/*/Mod{module:05}/Content")
    }));
    out
}

/// The number the rule at `index` of `paths` names: `index` itself, or, with
/// `shuffled`, its place in a scrambled order, as an unsorted authored list
/// gives. 7919 is prime, so where it does not divide `paths`, every number below
/// `paths` is named once.
fn authored(index: usize, paths: usize, shuffled: bool) -> usize {
    if shuffled {
        index * 7919 % paths
    } else {
        index
    }
}

/// Bytes the process holds resident, for a footprint measured as a delta.
///
/// Page-granular and process-wide, so it resolves a batch rather than one
/// filter, which is far smaller than a page. Nothing exposes this portably, so
/// elsewhere the footprint reads as absent and the build timing still runs --
/// the same bargain `path_allocations` strikes with its interposer.
#[cfg(target_os = "linux")]
fn resident_bytes() -> Option<usize> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: usize = statm.split_whitespace().nth(1)?.parse().ok()?;
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    usize::try_from(page_size).ok().map(|size| pages * size)
}

#[cfg(not(target_os = "linux"))]
fn resident_bytes() -> Option<usize> {
    None
}

/// The allocations the process has made and the heap bytes it holds, where the
/// interposer counts them ([`allocations`]), which needs glibc's allocator selected.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn heap() -> Option<(u64, usize)> {
    let count = allocations()?;
    // SAFETY: `mallinfo2` takes no arguments and only reads the allocator's statistics.
    let info = unsafe { libc::mallinfo2() };
    Some((count, info.uordblks + info.hblkhd))
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn heap() -> Option<(u64, usize)> {
    None
}

/// Builds `rules` `batch` times, reporting the time one build costs and how far
/// the process grows while holding all of them at once.
///
/// The first build is discarded, so the allocator's arenas are already grown
/// when the batch is measured and the delta is the filters rather than the
/// allocator reaching for pages.
fn report_build(label: &str, batch: usize, rules: &[String]) {
    let warm = build_from(rules);
    let lines = warm.ignore.len();
    drop(warm);

    let before = resident_bytes();
    let heap_before = heap();
    let start = Instant::now();
    let mut held = Vec::with_capacity(batch);
    for _ in 0..batch {
        held.push(build_from(rules));
    }
    let elapsed = start.elapsed();
    let heap_after = heap();
    let after = resident_bytes();

    println!(
        "{label:<12} {:>6} rules -> {lines:>6} lines   {:>9.1} us/build",
        rules.len(),
        elapsed.as_nanos() as f64 / batch as f64 / 1_000.0
    );
    match (before, after) {
        (Some(before), Some(after)) if after > before => println!(
            "{:<12} resident +{} KiB over {batch} filters = {} bytes/filter",
            "",
            (after - before) / 1024,
            (after - before) / batch
        ),
        (Some(_), Some(_)) => println!(
            "{:<12} resident grew by less than a page over {batch} filters",
            ""
        ),
        _ => println!("{:<12} resident size unavailable on this platform", ""),
    }
    if let (Some((count_before, bytes_before)), Some((count_after, bytes_after))) =
        (heap_before, heap_after)
    {
        println!(
            "{:<12} heap {} allocations/filter, {} bytes/filter",
            "",
            (count_after - count_before) / batch as u64,
            bytes_after.saturating_sub(bytes_before) / batch
        );
    }

    drop(held);
}

/// What a filter costs to build and to hold, for the shapes a repository meets:
/// the file a user authors, the one a diff synthesizes, and one whose paths sit
/// in a single directory, sorted and not.
///
/// Reported rather than compared. There is no threshold worth asserting here --
/// a loose one catches nothing and a tight one breaks on an unrelated change --
/// and what earns this its place is a number to hold the next change to the
/// filter against.
#[test]
#[ignore = "benchmark: run on demand with --ignored"]
fn build_cost_and_resident_size() {
    lore_base::own_process!();
    report_build("authored", 400, &rules());
    report_build("synthesized", 8, &synthesized_rules(10_000));
    report_build("wide", 8, &wide_rules(10_000, false));
    report_build("shuffled", 8, &wide_rules(10_000, true));
    report_build("keyed", 8, &keyed_rules(10_000, false));
    report_build("keyed/shuf", 8, &keyed_rules(10_000, true));
}

fn paths(list: Vec<(String, bool)>) -> Vec<(RelativePath, bool)> {
    list.into_iter()
        .map(|(path, is_dir)| {
            (
                RelativePath::new_from_initial_path(&path).expect("valid path"),
                is_dir,
            )
        })
        .collect()
}

/// Reports nanoseconds per call.
fn time(label: &str, calls: usize, run: impl Fn() -> usize) {
    let start = Instant::now();
    let sink = run();
    let elapsed = start.elapsed();
    println!(
        "{label:<18} {:>7.0} ns/call  ({:?} total, sink {sink})",
        elapsed.as_nanos() as f64 / calls as f64,
        elapsed
    );
}

/// `Filter::excludes` over paths spanning every rule kind.
#[test]
#[ignore = "benchmark: run on demand with --ignored"]
fn excludes_throughput() {
    lore_base::own_process!();
    let filter = build();
    let probes = paths(probe_paths());
    let excluded = probes
        .iter()
        .filter(|(path, is_dir)| filter.excludes(path, *is_dir, FilterMode::Full))
        .count();
    println!("probe paths        {} ({excluded} excluded)", probes.len());
    println!("compiled lines     {}", filter.ignore.len());

    const ROUNDS: usize = 20_000;
    time("excludes", ROUNDS * probes.len(), || {
        let mut sink = 0;
        for _ in 0..ROUNDS {
            for (path, is_dir) in &probes {
                sink += usize::from(filter.excludes(path, *is_dir, FilterMode::Full));
            }
        }
        sink
    });
}

/// `Filter::excludes` over a targets file, the shape `lore stage --targets` is
/// handed: many paths, far fewer directories.
#[test]
#[ignore = "benchmark: run on demand with --ignored"]
fn targets_file_throughput() {
    lore_base::own_process!();
    let filter = build();
    let targets = paths(
        target_list(2_000, 50)
            .into_iter()
            .map(|path| (path, false))
            .collect(),
    );
    let excluded = targets
        .iter()
        .filter(|(path, _)| filter.excludes(path, false, FilterMode::Full))
        .count();
    println!("targets            {} ({excluded} excluded)", targets.len());

    time("excludes/target", targets.len(), || {
        targets
            .iter()
            .filter(|(path, _)| filter.excludes(path, false, FilterMode::Full))
            .count()
    });
}

/// `Filter::excludes_subtree`, which `state::diff` asks of every directory it
/// meets to decide whether the subtree can be skipped whole.
#[test]
#[ignore = "benchmark: run on demand with --ignored"]
fn excludes_subtree_throughput() {
    lore_base::own_process!();
    let filter = build();
    let dirs: Vec<RelativePath> = probe_paths()
        .into_iter()
        .filter_map(|(path, _)| path.rsplit_once('/').map(|(parent, _)| parent.to_owned()))
        .map(|path| RelativePath::new_from_initial_path(&path).expect("valid path"))
        .collect();
    println!("directories        {}", dirs.len());

    const ROUNDS: usize = 20_000;
    time("excludes_subtree", ROUNDS * dirs.len(), || {
        let mut sink = 0;
        for _ in 0..ROUNDS {
            for dir in &dirs {
                sink += usize::from(filter.excludes_subtree(dir, FilterMode::Full));
            }
        }
        sink
    });
}

/// Queries about every 10th path `rules` re-includes, with `Maps` for a `*`: the
/// path as a directory, a file below it, and a sibling no rule names.
fn indexed_probes(rules: &[String]) -> Vec<(RelativePath, bool)> {
    let mut out = Vec::new();
    for rule in rules
        .iter()
        .filter_map(|rule| rule.strip_prefix('!'))
        .step_by(10)
    {
        let path = rule.trim_start_matches('/').replace('*', "Maps");
        out.push((path.clone(), true));
        out.push((format!("{path}/Probe.uasset"), false));
        out.push((format!("{path}x"), false));
    }
    paths(out)
}

/// Times the queries a walk asks of a filter of [`build_from`]`(rules)` over
/// [`indexed_probes`]: `excludes` for a whole path, one threaded step of
/// `child_excludes_tree` from the parent's states, and `excludes_subtree` for a
/// directory, which folds its ancestors without the memo.
fn report_queries(label: &str, rules: &[String]) {
    let filter = build_from(rules);
    let probes = indexed_probes(rules);
    let steps: Vec<(FilterStates, &RelativePath, bool)> = probes
        .iter()
        .map(|(path, is_dir)| (filter.parent_exclusion_states(path), path, *is_dir))
        .collect();
    let dirs: Vec<&RelativePath> = probes
        .iter()
        .filter(|(_, is_dir)| *is_dir)
        .map(|(path, _)| path)
        .collect();
    let excluded = probes
        .iter()
        .filter(|(path, is_dir)| filter.excludes(path, *is_dir, FilterMode::Full))
        .count();
    println!(
        "{label:<12} {} lines, {} probes ({excluded} excluded)",
        filter.ignore.len(),
        probes.len()
    );

    const ROUNDS: usize = 200;
    time(&format!("{label}/excludes"), ROUNDS * probes.len(), || {
        let mut sink = 0;
        for _ in 0..ROUNDS {
            for (path, is_dir) in &probes {
                sink += usize::from(filter.excludes(path, *is_dir, FilterMode::Full));
            }
        }
        sink
    });
    time(&format!("{label}/step"), ROUNDS * steps.len(), || {
        let mut sink = 0;
        for _ in 0..ROUNDS {
            for (parent, path, is_dir) in &steps {
                sink += usize::from(
                    filter
                        .child_excludes_tree(*parent, *path, *is_dir, FilterMode::Full)
                        .1,
                );
            }
        }
        sink
    });
    time(&format!("{label}/subtree"), ROUNDS * dirs.len(), || {
        let mut sink = 0;
        for _ in 0..ROUNDS {
            for dir in &dirs {
                sink += usize::from(filter.excludes_subtree(dir, FilterMode::Full));
            }
        }
        sink
    });
}

/// The queries of [`report_queries`] over filters of 1,000 lines or more, which
/// a step reads through the line index: the synthesized shape of
/// [`build_cost_and_resident_size`], and its wide and keyed shapes sorted.
#[test]
#[ignore = "benchmark: run on demand with --ignored"]
fn indexed_throughput() {
    lore_base::own_process!();
    report_queries("synthesized", &synthesized_rules(10_000));
    report_queries("wide", &wide_rules(10_000, false));
    report_queries("keyed", &keyed_rules(10_000, false));
}
