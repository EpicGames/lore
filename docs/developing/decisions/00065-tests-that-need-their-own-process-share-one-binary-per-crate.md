---
status: accepted
date: 2026-12-18
amended: 2026-12-28
---

# ADR-00065: Tests that need their own process share one binary per crate

## Context and Problem Statement

A test that changes process-wide state other tests would observe, or exercises process-level
behavior such as shutdown, needs a process of its own. Cargo builds each file directly in a crate's
`tests/` as a binary of its own, and such tests had a file each: 103 of the workspace's 125 test
binaries. Each of them linked the whole workspace below its crate and, on an optimized profile,
compiled again every generic instance it needed, the coroutines of the async functions it awaited
among them, and `cargo test` ran them one after another. How should such tests be built and run?

## Decision Drivers

- A test that needs its own process keeps one.
- Test names, `--list`, name filters and `--exact` work as in any test binary, under `cargo test`.
- The code a test binary compiles is compiled once per crate, not once per test file.
- No new dependency or runner.

## Considered Options

- One binary per test file.
- One `tests/standalone/` binary per crate, each test starting with `lore_base::own_process!()`, which
  runs it in a child process of that binary.
- One binary per crate with a custom harness (`harness = false`, for example `libtest-mimic`) that runs
  each test in a child process.
- Run the tests with `cargo nextest`, which runs every test in a process of its own.

## Decision Outcome

Chosen option: "One `tests/standalone/` binary per crate, with `own_process!()`", because it keeps
libtest as the harness (`--list`, filters, `--exact`, `--ignored` and the harness's own output
formats all unchanged; a test's output also carries the lines of its child's harness),
gives each test a process of its own under `cargo test`, and adds no dependency.

**Amended 2026-12-28:** `lore-integration-tests` keeps such tests in its one test target,
`integration`, each starting with `own_process!()`, rather than in a `tests/standalone/` binary: a
second binary would compile the suite's shared fixtures again and link the workspace a second time
in the suite's CI job. A module of `integration` that holds such a test says so in its
documentation, with the process-wide state the test needs the process for.

### Consequences

- Good, because a crate's standalone tests compile and link once: the workspace has 34 test binaries
  rather than 125. On a machine with 44 processors and 64 GiB, a cold build of the tests took 9,252
  CPU-seconds rather than 19,434 and peaked at 20.7 GiB of memory rather than 52.1, and an edit in
  `lore` followed by the unit suite took 148–151 s rather than 168–170.
- Good, because the tests of a standalone binary run side by side, each in its own child, where the
  binaries ran one after another.
- Bad, because the tests of a standalone binary share the machine while they run, so a test that
  holds a resource of the machine rather than of its process, such as a mount slot of a filesystem
  driver, keeps the others out with `#[serial_test::serial(<resource>)]`, which the harness's
  process holds while the child runs.
- Bad, because a test's name gains the module of its file (`shutdown::…` in `standalone`), and a test
  that starts its binary again for another test names it with `own_process::test_in`.
- Bad, because every process of the binary runs its constructors: a `#[ctor]` that sets process-wide state
  for one module's tests checks `own_process::runs_test_of` first.
- Bad, because a test that forgets `own_process!()` shares the binary's process with the harness's other
  tests: nothing checks that a test in `tests/standalone/` starts with it.

## More Information

`lore-base/src/test_util/own_process.rs` implements the macro; `testing.md` §2 says where a test goes.
A custom harness was not taken because it replaces libtest's argument handling and output formats,
which `cargo test` and CI rely on. `cargo nextest` would need a new tool on every machine and in CI,
and doesn't run doc tests.
