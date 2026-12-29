// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A stress suite for node ID changes between revisions, run by hand rather than in CI. See
//! `scripts/renumber-stress/README.md` for how the driver runs it.
//!
//! It commits revisions whose files and directories take every action, each combined with every
//! renumbering of its node to another slot, and checks the trees, the deltas, the history
//! pointers, the diffs, the merges and the file histories Lore stores and answers against a model
//! that tracks files by an identity of its own, never by node ID.
//!
//! - `matrix` runs every case of a finite matrix.
//! - `scenarios` runs batches of random cases on fixed seeds.
//! - `campaign` runs batches of random cases on seeds drawn from its own until its time is up.
//! - `batch` runs one batch of random cases again.
//! - `self-check` feeds checks of the harness cases they must report and cases they must pass.

mod harness;

use std::process::ExitCode;
use std::time::Duration;
use std::time::Instant;

use harness::cases::StepSet;
use harness::checks::Violations;
use harness::coverage::Coverage;
use harness::linear;
use harness::merges;
use harness::merges::MergeCase;
use harness::rng::Rng;
use lore_base::runtime::LORE_CONTEXT;
use lore_revision::revision::SOURCE_FILTER_THRESHOLD;

/// The exit code of a run that found violations.
const VIOLATIONS: u8 = 1;
/// The exit code of a command line it does not take.
const USAGE: u8 = 2;
/// The exit code of a run whose runtime could not be built.
const NO_RUNTIME: u8 = 3;

/// The seeds the `scenarios` mode runs.
const SCENARIO_SEEDS: [u64; 4] = [1, 2, 3, 4];

/// How many random cases a batch of `scenarios` and `campaign` runs.
const BATCH: usize = 200;

/// How many cases of the merge matrix one repository of [`matrix_merge_narrow`] runs at most: few
/// enough that the merged branch's changes from the merge base number fewer than
/// [`SOURCE_FILTER_THRESHOLD`].
const NARROW_CASES: usize = 1000;

/// How the branches of a run merge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Merging {
    /// The source branch into the target branch, by `lore branch merge`.
    IntoTarget,
    /// The target branch into the source branch, by `lore branch merge`.
    IntoSource,
    /// The source branch's latest revision onto the target branch's, as the server's
    /// fast-forward merge does, for cases the model merges with no conflict.
    FastForward,
}

/// What a way of merging runs of a list of merge cases.
type CasesOf = fn(&[MergeCase]) -> Vec<MergeCase>;

/// Each way of merging, with the cases of a list of merge cases it runs.
const MERGINGS: [(Merging, CasesOf); 3] = [
    (Merging::IntoTarget, <[MergeCase]>::to_vec),
    (Merging::IntoSource, <[MergeCase]>::to_vec),
    (Merging::FastForward, merges::conflict_free),
];

fn usage() -> ExitCode {
    eprintln!(
        "usage: renumber_stress matrix [--part line|merge|all] [--steps N] | scenarios | \
         campaign [--seconds N] [--seed S] | batch --seed S, each with [--no-renumbering] | \
         self-check; --steps, the line part's, not with --part merge\n\
         see scripts/renumber-stress/README.md"
    );
    ExitCode::from(USAGE)
}

/// Which parts of the matrix a `matrix` run runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Line,
    Merge,
    All,
}

/// A mode and its options, as the command line gives them.
#[derive(Clone, Copy, Debug)]
enum Mode {
    Matrix { part: Part, steps: usize },
    Scenarios,
    Campaign { seconds: u64, seed: Option<u64> },
    Batch { seed: u64 },
    SelfCheck,
}

/// The mode and the step set the command line `args` asks for, or `None` where it names an
/// unknown mode or option, an option its mode doesn't take, an option twice, a value that doesn't
/// parse, `--steps` with `--part merge`, which runs no line, or any option with `self-check`.
fn parse(args: &[String]) -> Option<(Mode, StepSet)> {
    let (mode, rest) = args.split_first()?;
    let takes: &[&str] = match mode.as_str() {
        "matrix" => &["--part", "--steps"],
        "scenarios" => &[],
        "campaign" => &["--seconds", "--seed"],
        "batch" => &["--seed"],
        "self-check" if rest.is_empty() => &[],
        _ => return None,
    };
    let mut set = StepSet::EVERY;
    let mut values: Vec<(&str, &str)> = Vec::new();
    let mut at = rest.iter();
    while let Some(arg) = at.next() {
        if arg == "--no-renumbering" {
            set = StepSet::NO_RENUMBERING;
            continue;
        }
        let name = takes.iter().find(|name| **name == arg.as_str())?;
        if values.iter().any(|(seen, _)| seen == name) {
            return None;
        }
        values.push((*name, at.next()?.as_str()));
    }
    let value = |name: &str| {
        values
            .iter()
            .find(|(seen, _)| *seen == name)
            .map(|(_, value)| *value)
    };
    let mode = match mode.as_str() {
        "matrix" => Mode::Matrix {
            part: match (value("--part").unwrap_or("all"), value("--steps")) {
                ("line", _) => Part::Line,
                ("merge", None) => Part::Merge,
                ("all", _) => Part::All,
                _ => return None,
            },
            steps: value("--steps").map_or(Some(2), |steps| steps.parse().ok())?,
        },
        "scenarios" => Mode::Scenarios,
        "self-check" => Mode::SelfCheck,
        "campaign" => Mode::Campaign {
            seconds: value("--seconds").map_or(Some(60), |seconds| seconds.parse().ok())?,
            seed: match value("--seed") {
                Some(seed) => Some(seed.parse().ok()?),
                None => None,
            },
        },
        _ => Mode::Batch {
            seed: value("--seed")?.parse().ok()?,
        },
    };
    Some((mode, set))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some((mode, set)) = parse(&args) else {
        return usage();
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("failed to build the runtime: {error}");
            return ExitCode::from(NO_RUNTIME);
        }
    };
    let found = runtime.block_on(async move {
        LORE_CONTEXT
            .scope(harness::instance::execution(), Box::pin(run(mode, set)))
            .await
    });
    if found == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(VIOLATIONS)
    }
}

/// Runs `mode` on the cases `set` makes, answering how many violations it found.
async fn run(mode: Mode, set: StepSet) -> usize {
    let mut coverage = Coverage::default();
    let mut found = 0;
    match mode {
        Mode::Matrix { part, steps } => {
            if part != Part::Merge {
                found += matrix_line(steps, set, &mut coverage).await;
            }
            if part != Part::Line {
                found += matrix_merge(set, &mut coverage).await;
            }
        }
        Mode::Scenarios => {
            for seed in SCENARIO_SEEDS {
                found += batch(seed, set, &mut coverage).await;
            }
        }
        Mode::Batch { seed } => found += batch(seed, set, &mut coverage).await,
        Mode::SelfCheck => found += harness::self_check::run().await,
        Mode::Campaign { seconds, seed } => {
            let seed = seed.unwrap_or_else(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(1, |elapsed| elapsed.as_nanos() as u64)
            });
            println!("NOTE seed {seed}");
            let mut seeds = Rng::new(seed);
            let end = Instant::now() + Duration::from_secs(seconds);
            while Instant::now() < end {
                found += batch(seeds.next_u64(), set, &mut coverage).await;
            }
        }
    }
    for (name, count) in &coverage.counts {
        println!("COVERAGE {name} {count}");
    }
    found
}

/// Runs the line part of the matrix, every sequence of `steps` steps of `set`, answering how many
/// violations it found.
async fn matrix_line(steps: usize, set: StepSet, coverage: &mut Coverage) -> usize {
    let cases = linear::every_sequence(steps, set);
    println!("NOTE matrix line {} cases of {steps} steps", cases.len());
    let mut violations = Violations::new(
        "matrix line".to_string(),
        cases.iter().map(linear::LineCase::label).collect(),
    );
    let promised: Vec<String> = harness::cases::promised(&set.every_step(), "")
        .into_iter()
        .collect();
    let before = counts(coverage, &promised);
    linear::run("renumber-line", &cases, coverage, &mut violations).await;
    keep_promises(&promised, &before, coverage, &mut violations);
    violations.count()
}

/// Runs the merge part of the matrix, every pair of steps of `set` merged each way, by
/// [`matrix_merge_narrow`] and by [`matrix_merge_wide`], answering how many violations it found.
/// Each way promises a renumbering of each kind the steps of `set` ask and the merges of its cases
/// ask, and a reuse of each kind they ask.
async fn matrix_merge(set: StepSet, coverage: &mut Coverage) -> usize {
    let pairs = merges::every_pair(set);
    let runs: Vec<(Merging, Vec<MergeCase>)> = MERGINGS
        .iter()
        .map(|(merging, select)| (*merging, select(&pairs)))
        .collect();
    for (merging, cases) in &runs {
        println!("NOTE matrix merge {merging:?} {} cases", cases.len());
    }
    let mut found = 0;
    for (merging, cases) in runs {
        let merge_steps: Vec<_> = cases.iter().map(|case| case.merge).collect();
        let mut promised = harness::cases::promised(&set.every_step(), "");
        promised.extend(harness::cases::promised(&merge_steps, merges::MERGE_PREFIX));
        let promised: Vec<String> = promised.into_iter().collect();
        found += matrix_merge_narrow(merging, &cases, &promised, coverage).await;
        found += matrix_merge_wide(merging, &cases, &promised, coverage).await;
    }
    found
}

/// Runs `cases` merged as `merging` says, cut into as few repositories as hold at most
/// [`NARROW_CASES`] each, their sizes differing by one at most ([`even_chunks`]), so each merged
/// branch's changes from the merge base number fewer than [`SOURCE_FILTER_THRESHOLD`] and no tree
/// is a small remainder with too few blocks for a renumbering into another block, answering how
/// many violations it found. It promises the counters of `promised` and
/// [`merges::MERGED_BRANCH_CHANGES_BELOW_THRESHOLD`].
async fn matrix_merge_narrow(
    merging: Merging,
    cases: &[MergeCase],
    promised: &[String],
    coverage: &mut Coverage,
) -> usize {
    let chunks = even_chunks(cases, NARROW_CASES);
    let mut promised = promised.to_vec();
    promised.push(merges::MERGED_BRANCH_CHANGES_BELOW_THRESHOLD.to_string());
    matrix_merge_run(
        (merging, &format!("{merging:?} narrow")),
        &chunks,
        0,
        &promised,
        coverage,
    )
    .await
}

/// `items` cut into as few runs as hold at most `most` each, the first `len % runs` of them one
/// longer than the others, so their lengths differ by one at most. None where `items` is empty.
fn even_chunks<T>(items: &[T], most: usize) -> Vec<&[T]> {
    let runs = items.len().div_ceil(most);
    let mut chunks = Vec::with_capacity(runs);
    let mut rest = items;
    for index in 0..runs {
        let (chunk, after) =
            rest.split_at(items.len() / runs + usize::from(index < items.len() % runs));
        chunks.push(chunk);
        rest = after;
    }
    chunks
}

/// Runs `cases` merged as `merging` says in one repository, the merged branch adding
/// [`SOURCE_FILTER_THRESHOLD`] files beside them, so its changes from the merge base number that
/// many or more, answering how many violations it found. It promises the counters of `promised`
/// and [`merges::MERGED_BRANCH_CHANGES_REACH_THRESHOLD`].
async fn matrix_merge_wide(
    merging: Merging,
    cases: &[MergeCase],
    promised: &[String],
    coverage: &mut Coverage,
) -> usize {
    let mut promised = promised.to_vec();
    promised.push(merges::MERGED_BRANCH_CHANGES_REACH_THRESHOLD.to_string());
    matrix_merge_run(
        (merging, &format!("{merging:?} wide")),
        &[cases],
        SOURCE_FILTER_THRESHOLD,
        &promised,
        coverage,
    )
    .await
}

/// Runs each of `chunks` in a repository of its own, merged as `merging` says, the merged branch
/// adding `padding` files beside the cases, and reports as `coverage` violations of the run named
/// `name` each counter of `promised` no chunk raised. Answers how many violations it found.
async fn matrix_merge_run(
    (merging, name): (Merging, &str),
    chunks: &[&[MergeCase]],
    padding: usize,
    promised: &[String],
    coverage: &mut Coverage,
) -> usize {
    let cases: usize = chunks.iter().map(|chunk| chunk.len()).sum();
    println!(
        "NOTE matrix merge {name} {cases} cases in {} repositories",
        chunks.len()
    );
    let before = counts(coverage, promised);
    let mut found = 0;
    for (index, chunk) in chunks.iter().enumerate() {
        println!(
            "NOTE matrix merge {name} repository {} of {}",
            index + 1,
            chunks.len()
        );
        let mut violations = Violations::new(
            format!("matrix merge {name} {}/{}", index + 1, chunks.len()),
            chunk.iter().map(MergeCase::label).collect(),
        );
        merge(
            merging,
            &format!("renumber-{}-{index}", name.replace(' ', "-")),
            chunk,
            padding,
            coverage,
            &mut violations,
        )
        .await;
        found += violations.count();
    }
    let mut violations = Violations::new(format!("matrix merge {name}"), Vec::new());
    keep_promises(promised, &before, coverage, &mut violations);
    found + violations.count()
}

/// Runs `cases` on two branches in a repository named for `name`, the merged branch adding
/// `padding` files beside them, and merges them as `merging` says. Each way's run is boxed, once
/// per repository, so the future holds none of them inline.
async fn merge(
    merging: Merging,
    name: &str,
    cases: &[MergeCase],
    padding: usize,
    coverage: &mut Coverage,
    violations: &mut Violations,
) {
    match merging {
        Merging::IntoTarget => {
            Box::pin(merges::merge_into_target(
                name, cases, padding, coverage, violations,
            ))
            .await;
        }
        Merging::IntoSource => {
            Box::pin(merges::merge_into_source(
                name, cases, padding, coverage, violations,
            ))
            .await;
        }
        Merging::FastForward => {
            Box::pin(merges::fast_forward_merge(
                name, cases, padding, coverage, violations,
            ))
            .await;
        }
    }
}

/// The counts `coverage` holds of each of `names`.
fn counts(coverage: &Coverage, names: &[String]) -> Vec<u64> {
    names.iter().map(|name| coverage.count_of(name)).collect()
}

/// Reports as `coverage` violations of a matrix part each counter of `promised` it left at its
/// count `before` it, and each renumbering a kind of step asked and no case of that kind got,
/// taking every kind noted.
fn keep_promises(
    promised: &[String],
    before: &[u64],
    coverage: &mut Coverage,
    violations: &mut Violations,
) {
    for (name, before) in promised.iter().zip(before) {
        if coverage.count_of(name) == *before {
            violations.push("coverage", format!("no case counted {name}"));
        }
    }
    for (kind, got) in std::mem::take(&mut coverage.asked) {
        if !got {
            violations.push("coverage", format!("no case got the renumbering {kind}"));
        }
    }
}

/// Runs one batch of random cases of `set` drawn from `seed`: cases on one line, and pairs merged
/// one way. Answers how many violations it found.
async fn batch(seed: u64, set: StepSet, coverage: &mut Coverage) -> usize {
    println!("NOTE running batch seed {seed}");
    let mut rng = Rng::new(seed);
    let cases = linear::random_cases(&mut rng, BATCH, set);
    let mut found = Violations::new(
        format!("batch seed {seed} line"),
        cases.iter().map(linear::LineCase::label).collect(),
    );
    linear::run(&format!("renumber-{seed}"), &cases, coverage, &mut found).await;
    let pairs = merges::random_pairs(&mut rng, BATCH, set);
    let (merging, select) = *rng.pick(&MERGINGS);
    let pairs = select(&pairs);
    println!(
        "NOTE batch seed {seed} merges {} cases {merging:?}",
        pairs.len()
    );
    let mut merged = Violations::new(
        format!("batch seed {seed} merge {merging:?}"),
        pairs.iter().map(MergeCase::label).collect(),
    );
    merge(
        merging,
        &format!("renumber-{seed}-merge"),
        &pairs,
        0,
        coverage,
        &mut merged,
    )
    .await;
    let count = found.count() + merged.count();
    println!(
        "RUN batch seed {seed} {}",
        if count == 0 { "ok" } else { "failed" }
    );
    count
}
