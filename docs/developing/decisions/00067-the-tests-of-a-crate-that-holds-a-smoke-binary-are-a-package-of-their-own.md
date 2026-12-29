---
status: accepted
date: 2026-12-20
amended: 2026-12-27
---

# ADR-00067: The tests of a crate that holds a smoke binary are a package of their own

## Context and Problem Statement

The smoke tests ran the `lore` and `loreserver` binaries that
`cargo build --release -p lore-client -p lore-server --bin lore --bin loreserver` built into
`target/release/`, with no test hook, as the shipped build has none. Cargo builds a package's
binaries whenever it builds that package's integration tests, so that a test can find them through
`CARGO_BIN_EXE_<name>`, and it builds them with the features of the test build, `test-util` among
them, into the same path. So after `cargo test --release`, `target/release/lore` and
`target/release/loreserver` carried the test hooks of the crates below them, and a smoke run that
followed tested binaries with test hooks. No test of `lore-client` or `lore-server` used
`CARGO_BIN_EXE_*`, so every test build also compiled and linked the two binaries for nothing. How
should the tests of those two crates be built so that a test build never replaces a smoke binary?

## Decision Drivers

- The smoke suite runs only binaries without test hooks, whatever ran before it, without a rule a
  developer must remember. **Amended 2026-12-27:** the smoke binaries of a local build carry
  `test-util`, and the driver that holds is that no test build writes a binary the smoke suite
  runs. A binary built with `test-util` must do what one built without it does while no test arms
  it (`testing.md`, *Test points stay inert unless a test arms them*).
- The package names, binary names and library paths that repositories building against this one
  use, and the binaries the smoke build's command builds, stay as they are.
- Every test keeps its name and what it asserts.
- No tool beyond cargo, on Linux, Windows and macOS alike.

## Considered Options

- The tests stay in `lore-client` and `lore-server`; the smoke harness refuses binaries with test
  hooks, and the documented workflow builds the smoke binaries again before a smoke run.
- The tests stay in `lore-client` and `lore-server`; the smoke binaries build into a target directory
  of their own, which no test build writes to.
- The tests of each crate are a package of their own, nested in the crate's `tests/` directory,
  which reaches the crate as a library.

## Decision Outcome

Chosen option: "The tests of each crate are a package of their own", because it makes the overwrite
impossible rather than detected, and the test build no longer compiles and links the two binaries.
A target directory of its own for the smoke build leaves the binaries in `target/release`, which the
smoke suite's defaults run, as a test build writes them, so it relies on a rule a developer must
remember. **Amended 2026-12-27:** the overwrite this prevents is a test build's: a test build still
writes neither binary. The smoke binaries carry `test-util` themselves, built by `cargo
smoke-binaries` into `target/debug`, which the smoke suite's defaults run, in the target directory
of the unit tests' build. A plain `cargo build` writes the same paths without `test-util`, and
`liblore`, and on Windows each executable, is one file in `deps` for both variants. Cargo links
`liblore` again at each switch on Linux, and `scripts/build-both.py` doesn't rely on that: it
removes such a file built without `test-util` before the alias and checks afterwards that the
smoke suite runs artifacts built with `test-util`.

- `lore-client`'s tests are the package `lore-client-tests` (`lore-client/tests/Cargo.toml`), and
  `lore-server`'s are `lore-server-tests` (`lore-server/tests/Cargo.toml`), each with the test
  binaries of its crate, whose sources stay where they were. Each depends on its crate with
  `test-util`, and on what its tests use, as dev-dependencies.
- `lore-client` and `lore-server` set `autotests = false`, and their dev-dependencies move with the
  tests, so that building an example, such as the `uds-bench` the container smoke tests run, builds
  the crate without `test-util`. `lore-server`'s `quic-peer-bench` example, which takes its
  certificates from `test-util`, requires a feature of its own that turns it on, and
  `lore-server-tests` turns that feature on so that test and clippy runs still build the example.
- A feature the tests are run with (`oodle`) is a feature of the test package that enables the
  crate's. A test that needs a feature of the crate is declared through a macro the crate exports
  with `test-util`, which expands as the crate was built (`lore_server::cfg_oodle!`), not under the
  test package's feature: it compiles whenever the crate it links has the feature, whichever
  package turned it on.
- A crate that comes to hold a binary the smoke tests run moves its tests the same way.

### Consequences

- Good, because after any sequence of the smoke build and test builds, the smoke binaries in
  `target/release/` are the smoke build's. **Amended 2026-12-27:** in `target/debug`, after any
  sequence of test builds and `cargo smoke-binaries`, the binaries and `liblore` are the alias's. A
  plain `cargo build` in between is another build of them, and which of the two `liblore`, or on
  Windows which executable, `target/debug` holds then depends on the order of those builds
  (`running-tests.md`, *One build for both suites*). No documented command builds the alias into `target/release`.
- Good, because the test build builds neither binary: it compiles two binary crates and links two
  large binaries fewer, cold and after every edit below them.
- Good, because the package and binary names and the library paths are as they were, and the
  smoke build's command builds the same binaries. The documented command adds
  `--target-dir target/smoke` only so that it can run while a test build runs: cargo locks a
  target directory for the whole of a build. **Amended 2026-12-27:** the smoke build's command is
  `cargo smoke-binaries`, run after the unit tests' build in its target directory, with no target
  directory of its own.
- Bad, because one crate's tests run under another package's name:
  `cargo test --release -p lore-client-tests --test unit <name>`, not `-p lore-client`.
  `cargo test -p lore-client` and `-p lore-server` run none of these tests, and a script outside
  this repository that runs them that way runs nothing, without failing.
- Bad, because a test's `CARGO_MANIFEST_DIR` and working directory are its package's, one level
  down: a test that finds a file of its crate from them goes up one directory (`lore-server`'s
  `settings` tests find `config/` as `../config`).
- Bad, because a test package declares the dependencies its tests use, which were the crate's own
  before.
- Bad, because a test of a feature of the crate needs the crate to export a macro for it: a `cfg`
  of the test package would drop the test without failing when the crate gets the feature from
  another package.
- Bad, because a command that selects the binaries and the tests at once, such as
  `cargo build --release --all-targets`, still builds the binaries with the tests' features.
- **Amended 2026-12-27:** the smoke binaries of a local build carry `test-util`. After the unit
  tests' build, `cargo smoke-binaries`, an alias in `.cargo/config.toml`, builds `lore`,
  `loreserver` and `liblore` with the test build's features into the same target directory,
  reusing everything it compiled, and the smoke suite runs them; `test-util` must not alter
  behaviour when nothing in a unit or integration test arms it (`testing.md`, *Test points stay
  inert unless a test arms them*). The test packages still keep a test build from building the
  binaries, so a test build doesn't write or link them. The binaries that ship carry no
  `test-util`: the workspace-hack check fails where a normal build, or a normal or build dependency
  in a member's manifest, turns it on.

## More Information

`testing.md` §2 ("A crate that holds a smoke binary keeps its tests in a package of their own")
states the rule.
