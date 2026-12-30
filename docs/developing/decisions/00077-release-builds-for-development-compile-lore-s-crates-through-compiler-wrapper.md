---
status: accepted
date: 2026-12-25
amended: 2026-12-30
---

# ADR-00077: Dev builds for development compile Lore's crates through a compiler wrapper

## Context and Problem Statement

Agents and developers built and tested on the `release` profile ([running tests](../code-standards/running-tests.md#build-profile)),
and a cold build of the workspace's crates, the unit suite's above all, took minutes. CI's
`release` validation builds compiled Lore's crates through a copy of the compiler wrapper
`scripts/lore-crate-flags/lore-crate-flags.rs`, which gives them unstable options on the stable
compiler: shared generics and parallel front-end threads, and for their libraries
`-Clink-dead-code`. Its doc comment lists the options and why. Plain cargo commands used none of
them.

How do agents and developers get the fastest `release` builds, cold and while iterating, with
those options?

## Decision Drivers

- Cold builds and rebuilds after an edit are as short as they can be.
- The options are listed in one place, and the instructions name it rather than repeat them.
- An sccache a developer uses keeps caching.
- A plain `cargo build --release` and `cargo unit` build as before.
- Measurements of run time, allocations and memory copies stay on the code a plain build makes.
- The shipped profile, `release-lto`, and CI's builds don't change. **Amended 2026-12-27:** the
  shipped profile is `release`, which `release-lto` inherits unchanged, and a plain
  `cargo build --release` builds it. **Amended 2026-12-27:** `release-lto` was removed, and
  `release` is the shipped build. **Amended 2026-12-29:** CI's lint job lints through the script,
  as below. **Amended 2026-12-30:** the jobs of GitHub's pull request workflow build
  through it, as below.

## Considered Options

- A script, `scripts/lore-crate-flags/cargo.py`, that runs any cargo command through the wrapper.
- The options in `.cargo/config.toml`, for every build.
- `cargo unit`'s launcher running its build through the wrapper itself.

## Decision Outcome

Chosen option: "A script that runs any cargo command through the wrapper", because it is the only
option that gives every `release` build and test run the options on Linux, macOS and Windows while
the plain commands, `release-lto` and CI stay as they are. **Amended 2026-12-27:** `release-lto`
was removed, and `release` is the shipped build. **Amended 2026-12-29:** CI's lint job lints
through the script, as the consequences below describe. **Amended 2026-12-30:** the
jobs of GitHub's pull request workflow build through it too.

The script compiles the wrapper with plain `rustc` once per content of its source into the target
directory, and runs cargo with it as both `RUSTC_WRAPPER` and `RUSTC_WORKSPACE_WRAPPER`. Cargo
hashes the workspace wrapper's path into each workspace member's `-C metadata`, so the members
built through it keep files of their own beside a plain build's, but for the files in `deps` of a
cdylib, and of an executable on Windows, and a change to the wrapper's source builds them again.
The compiler wrapper cargo would otherwise use becomes the wrapper's inner wrapper.
`scripts/build-both.py` builds, and runs `cargo unit`, through it, and the instructions agents
follow give the script's commands. Local builds keep the profile's settings: 8 code generation
units for `lore-revision` and `lore` made incremental rebuilds slower.

The options stay listed in the wrapper's doc comment alone. A change to them is measured again as
below, and the measurements in [running tests](../code-standards/running-tests.md#the-fastest-dev-builds)
change with it.

### Consequences

- Good, because a cold build of the binaries, and of the unit suite, takes about half the time, and
  a rebuild after an edit takes about as long, the unit suite's a little less.
- Good, because local builds compile Lore's crates with CI's options.
- Bad, because code built through the wrapper runs CPU-bound work slower: `-Clink-dead-code` stops
  functions that several code generation units use from being inlined across them. The unit suite
  runs about 1.3 times as long, and a measurement of run time, allocations or memory copies builds
  plainly, into a target directory of its own.
- Bad, because the commands need Python, which the smoke suite and `scripts/build-both.py` already
  need, run from the repository's root.
- Neutral, because the unstable options rest on `RUSTC_BOOTSTRAP`, which the wrapper sets to each
  Lore crate's name alone.
- Amended 2026-12-27: development builds and test runs, `cargo unit`, `scripts/build-both.py` and
  the smoke suite's default binaries among them, use the `dev` profile, whose settings `release`
  shares, so the decision and its measurements below apply to `dev` builds, and the `release`
  commands of ADR-00067, ADR-00068 and ADR-00069 run on `dev`. A `release` build stays a valid
  explicit choice and builds through the wrapper the same way. `cargo check`, `cargo clippy` and an
  editor's rust-analyzer build in the same `debug` directory and wait for a build there, and a
  build waits for them, unless they are given a target directory of their own. **Amended
  2026-12-27:** `release` is the shipped build's profile, and its settings are no longer `dev`'s.
  Build it plainly, with `cargo build --release`: through the script, the wrapper gives Lore's
  crates its options in that build too, `-Clink-dead-code` among them, so its binaries are not the
  shipped ones. The wrapper reads no profile and changes no profile
  setting, and a plain cargo command never runs it: only the script names it as `RUSTC_WRAPPER`
  and `RUSTC_WORKSPACE_WRAPPER`.
- Amended 2026-12-29: the lint and `cargo check` run through the script too.
  `python3 dev.py check` and the pre-commit hook `.pre-commit-clippy.py` run one clippy command
  through it, and `python3 dev.py clippy` and `python3 dev.py cargo-check` run any other. CI's lint
  job runs the hook, so it lints through the script too: its lint step took 116 s, against 164 to
  194 s in the jobs of three other changes on the same day that linted plainly, one run each. The
  State's scenarios and its stress suite build plainly: the wrapper adds more to
  their run than it saves in their build, as the scenarios ran 406 to 420 s rather than 87 s, and
  the stress harness completed 28 to 33% fewer runs in a chaos campaign's time. The store stress
  suite, whose run wasn't measured, stays plain too. So do the scripts that measure future sizes,
  run time, allocations or instructions, `scripts/type-sizes.py`,
  `scripts/instruction-gate/gate.py` and `scripts/allocations/`.
  `scripts/unit-test-roots/sweep.py`, which measures the builds of the unit test binaries, builds
  through the script, with the options of developers' builds and of CI's change-request validation.
  [running tests](../code-standards/running-tests.md#the-fastest-dev-builds) gives what each command
  reuses.
- Amended 2026-12-30: the jobs of GitHub's pull request workflow,
  `.github/workflows/pr-validate.yml`, build through the script. On 4 processors, two x86-64 cores
  with two threads each, with rustc 1.101.0, `CARGO_INCREMENTAL=0` and an empty target directory,
  the unit job's build took 18.7 and 20.4 min through the wrapper and 38.4 and 38.9 min plainly,
  two runs each, and its suite 3.8 min against 3.1 min, one run each. The integration job's build
  took 7.8 min against 12.2 min, one run each; its suite, which needs services, wasn't run. The
  smoke job builds through the script so that every job builds in the same way: two runs each,
  which included the tests marked `slow` that the job leaves out, showed no clear gain and no
  clear loss. Its build took 7.3 and 7.4 min through the wrapper and 9.9 and 10.0 min plainly, but
  its suite used about 30% more processor time on the wrapper's binaries, and the two together
  took 17.4 and 18.8 min against 17.8 and 20.8 min. The machine has no FUSE, so the tests that
  mount it didn't run.

## Pros and Cons of the Options

### The options in `.cargo/config.toml`, for every build

- Good, because every command gets them without a script.
- Bad, because `release-lto` and the shipped binaries would get them too, or need a profile of their
  own (**amended 2026-12-27:** `release`, the shipped build's profile), and `rustflags` would need
  `RUSTC_BOOTSTRAP` for every crate, the dependencies included.

### `cargo unit`'s launcher running its build through the wrapper itself

- Good, because `cargo unit` would be fast with no change to the command.
- Bad, because `cargo run` builds the launcher plainly, and its build through the wrapper builds
  the launcher's binary again, under another `-C metadata`, over the running executable, which
  Windows refuses.
- Bad, because `cargo build` and `cargo test` would still need another way.

## More Information

The project measured the decision on x86-64 Linux, on a shared machine with 44 processors, with
rustc 1.99.1 and `CARGO_BUILD_JOBS=44`, in whole builds with the arms alternating, three runs each, four of the unit suite's run,
without sccache. A cold build had the dependencies built, touched `lore-error-set-macro` and
`lore-macro`, which every workspace crate depends on, and removed the incremental caches; an edit
changed one line in a function body of `lore-revision` or of `lore`. The table gives the medians:

| Build | Plain | Through the wrapper | Wrapper, 8 units |
| --- | --- | --- | --- |
| `cargo build --release`, cold | 271 s | 155 s | 122 s |
| Same, `CARGO_INCREMENTAL=0` | 220 s | 122 s | 120 s |
| `cargo test --release --no-run`, cold | 356 s | 186 s | 188 s |
| Same, `CARGO_INCREMENTAL=0` | 349 s | 189 s | 180 s |
| `cargo build --release` after an edit in `lore-revision` | 25 s | 25 s | 46 s |
| `cargo build --release` after an edit in `lore` | 8.0 s | 8.4 s | 14 s |
| `cargo test --release --no-run` after an edit in `lore-revision` | 31 s | 29 s | 52 s |
| `cargo test --release --no-run` after an edit in `lore` | 11 s | 8.3 s | 18 s |
| `cargo unit`, the run once built, four runs | 50 s | 67 s | |

"8 units" gives `lore-revision` and `lore` 8 code generation units; in an incremental build it makes rebuilds slower, so local builds keep the profile's settings.
Earlier measurements, on Linux and Windows, found what `-Clink-dead-code` costs at run time
in a `release` build: `stage` 33% slower on Linux, and on Windows `stage --scan` 24%,
`commit` 5% and `status --scan` 6% slower over 10,000 files, and the smoke suite's wall time 0.7%
longer.
