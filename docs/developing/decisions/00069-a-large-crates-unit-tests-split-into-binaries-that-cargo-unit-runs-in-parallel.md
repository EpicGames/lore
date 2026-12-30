---
status: accepted
date: 2026-12-19
amended: 2026-12-30
---

# ADR-00069: A large crate's unit tests split into binaries that `cargo unit` runs in parallel

## Context and Problem Statement

`testing.md` built each crate's `tests/unit/` as one test binary, and `cargo test` ran the test
binaries one after another. `lore-revision`'s unit test binary held most of the workspace's unit
tests. Compiled as one crate, it was the last unit of a cold test build, which waited on it long
after every other unit was done, and an edit of one of its tests recompiled all of it. Its run
bounded the suite's run. Splitting it into several binaries compiles them in parallel and rebuilds
only the binary that holds an edited test, but `cargo test` waits on each binary's slowest test in
turn, so every binary added to the split adds to the suite's run. How should the unit tests be built
and run so that the cold build, the rebuild after an edit and the suite's run are all short?

## Decision Drivers

- The cold build of the unit tests, the time from an edit of a test to its result, and the time the
  suite takes to run, together.
- Every test keeps its name, its assertions and, where it needs one, a process of its own.
- No tool beyond the Rust toolchain, on Linux, Windows and macOS alike, and the doc tests still run.
- `cargo test` keeps working, with the same tests and results.

## Considered Options

- One unit test binary per crate, run by `cargo test`.
- Several unit test binaries for a large crate, run by `cargo test`.
- Several unit test binaries for a large crate, run by `cargo nextest`.
- Several unit test binaries for a large crate, run in parallel by a launcher of the repository's
  own, `lore-test-launcher`, behind the cargo alias `unit`.

## Decision Outcome

Chosen option: "Several unit test binaries for a large crate, run in parallel by a launcher of the
repository's own", because it shortens the cold build, the rebuild after an edit and the suite's
run without a new tool and without a change of what a test may rely on.

- A crate whose unit test binary bounds the cold test build, or the rebuild after an edit of one of
  its tests, splits `tests/unit/` along module lines into several binaries, each a `[[test]]` of its
  `Cargo.toml` with its root in `tests/unit/`, where `main.rs` stays the root of `unit`. Each
  module's tests are in exactly one binary, and a fixture that tests of several binaries use is a
  `fixture` child module that each binary declares. `scripts/unit-test-roots/generate.py` writes the
  roots from one table per crate, and checks that each file holding a test is declared by exactly
  one root; the pre-commit hook runs the check. Today that crate is `lore-revision`, in eight
  binaries: of the counts measured before this decision, eight was the one that made neither the
  cold build nor the rebuild after an edit slower, with 44 build jobs and with 12. **Amended
  2026-12-29:** the builds this record measures are plain cargo's.
  `scripts/unit-test-roots/sweep.py`, which measures a binary count, builds through the compiler
  wrapper ([ADR-00077](00077-release-builds-for-development-compile-lore-s-crates-through-compiler-wrapper.md)),
  so its times don't compare with them.
- `cargo unit [cargo test options] [TESTNAME] [-- libtest options]` builds as `cargo test --release`
  builds, then runs the test binaries in parallel, longest first, within one budget of test threads
  shared out among the binaries running at once, while cargo runs the doc tests, each in a process
  of its own as under `cargo test`. It runs every binary whether or not another failed, as
  `cargo test --no-fail-fast` does, prints each binary's output whole, then each failed test and
  how to run it again, and exits as `cargo test` does. `cargo test --release` still runs the same
  tests, one binary after another. **Amended 2026-12-30:** the launcher starts first the binaries
  whose tests ran the most thread-seconds in the previous run, not those that took longest, since a
  binary's wall time depends on the threads it had.
- A test that needs a process of its own stays in the crate's `tests/standalone/` binary
  ([ADR-00065](00065-tests-that-need-their-own-process-share-one-binary-per-crate.md)).

### Consequences

- Good, because the binaries of a split crate compile in parallel, and an edit of a test rebuilds
  only its binary. On a machine with 44 processors and 64 GiB, a cold build of the workspace's
  tests took 482–544 s rather than 1,058–1,100 s with 44 build jobs, and 852 s rather than
  1,108 s with 12; after an edit of one of `lore-revision`'s unit tests, the rebuild took
  4.4–4.5 s rather than 27–29 s, and the rebuild and the run of its binary 15 s rather than
  64–68 s.
- Good, because the suite's run is bounded by its longest binary, not by the sum of the binaries:
  `cargo unit` ran the unit suite in 78–125 s, where `cargo test --release` took 190–210 s
  before the split.
- Good, because the launcher needs nothing but the Rust toolchain, runs the doc tests, and leaves
  libtest as the harness: test names, filters, `--exact`, `--ignored`, `--nocapture` and the output
  of each binary are those of `cargo test`.
- Bad, because a test in another binary than `unit` is run by that binary's name
  (`--test unit_stage`); `cargo unit -p <crate> <name>` finds it in any of them.
- Bad, because the roots of a split crate list its modules: a new module goes in its parent's file
  or in the table, and a module in no root runs no test. The check guards against a module in two
  roots or in none.
- Bad, because each binary compiles again the generic code its tests reach, the futures they await
  among it: a split of tests that reach the same code costs build CPU time and shortens nothing.
  The cold build of the workspace's tests took 12,020–14,492 CPU-seconds rather than
  9,344–9,648 with 44 build jobs, and 9,641 rather than 7,993 with 12, and its peak memory, the
  eight binaries compiling at once, rose from 22–23 GiB to 44–45 GiB with 44 jobs, and from
  23 GiB to 36 GiB with 12. `cargo test --release`, which runs the binaries one after another,
  took 224–269 s.
- Bad, because the binaries run at once, so a test that passed only because nothing ran beside it
  can fail, and a test that counts on a time window gets less of the machine.
- Bad, because the launcher is code to maintain, and it relies on cargo's `target.<triple>.runner`
  and its JSON messages, on libtest's text output, and on `RUSTDOC_DOCTEST_BIN_PATH`, an internal
  of rustdoc's merged doc test binaries, to run each doc test in a process of its own as
  `cargo test` does. Where rustdoc renames it, the doc tests of a crate run in one process, and
  nothing fails.

## More Information

`lore-test-launcher/src/lib.rs` documents the launcher; `running-tests.md` says how to run
the tests, and `testing.md` §2 when and how a crate splits. `cargo nextest` was not taken: it is a tool beyond the
toolchain, runs no doc tests, and runs every test in a process of its own.
