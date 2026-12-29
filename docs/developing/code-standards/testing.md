# Lore testing standards

This document defines the standard patterns for testing across the Lore codebase.

## Overview

| Type | Location | Framework | Purpose |
| --- | --- | --- | --- |
| **Unit tests** | `tests/unit/` in each crate | Rust/tokio | Module-level testing |
| **Standalone tests** | `tests/standalone/` in each crate | Rust/tokio | Tests that need a process of their own |
| **Smoke tests** | `scripts/test/` | Python/pytest | CLI and server testing |
| **Load tests** | Internal infrastructure | Internal harness | Performance testing |

---

## 1. Target risk at the cheapest tier that can find the fault

Test effort follows risk, not line count. Business logic — session state, ordering guarantees, allocation and placement decisions — earns thorough tests. Plumbing and trivial code earn few or none. A test that restates the implementation costs maintenance and finds nothing.

Then split by what you are checking:

- **Edge cases, variants, boundaries, and error paths → unit tests.** They are cheap, so be exhaustive.
- **Happy paths → tests that run against real things.** Mocks cannot tell you whether this works wired to a real dependency or assembled into the binary we ship, and it is not worth asking twenty times over.

Assert on outcomes, not on wording. Check `Ok` or `Err` and the error variant, never a substring of the message. Message text is presentation: it changes for readability and the test fails for no reason, or it stops matching a real regression and passes for no reason.

### What a change tests

A change must come with its tests. Write them with the code, not after review.

- **A fix must carry a test that fails without it.** A defect found in use or in review gets a unit test that reproduces it, or a smoke test when it shows only across the binaries.
- **Each behavior a change adds or changes must have a test.** In business logic, that includes each new branch, limit, and error path. Trivial code needs none, as above.
- **Confirm each new test fails without its change.** A test that passes either way gives no assurance.
- **Test each variant the change reaches.** Where code dispatches over filesystem providers (`StaticDispatchInstanceOperation::Os` and `Swfs`), stores, or platforms, test each variant the change touches. Where a variant can't run in the suite, the change's description says which and why.
- **Test a bound the code relies on past its limit.** A limit on memory, concurrency, or batch size gets a test with more input than the limit, which checks that the limit holds.
- **Extend the existing harness.** Build on the fixtures the test's binary already has, such as `test_store_create`, `TestOperation`, and the smoke fixtures `new_lore_repo` and `scratch_dir`, rather than a setup of your own. A fixture a second test needs goes beside the others.

### The tiers

Cheapest first. Cost tracks how much must be standing before the test can run.

| Tier | Answers | Location | Needs |
| --- | --- | --- | --- |
| Unit | Is this logic correct across all its cases? | `tests/unit/` | Nothing |
| Smoke | Does a real user flow work across the binaries? | `scripts/test/`, `@pytest.mark.smoke` | `lore` and `loreserver` binaries built |

Edge cases belong in unit tests. The smoke test covers the happy path only.

### Build profile

Build and run tests on the `dev` profile, the one `cargo build` and `cargo test` use without `--release` or `--profile`, one test or a full suite alike. It optimizes the code, and compiles incrementally and without link-time optimization, to keep a rebuild after an edit short, and the same builds serve every test run. Its code runs slower than that of `release`, the shipped build's profile, which `cargo build --release` builds with fat link-time optimization, `panic = "abort"` and neither debug assertions nor overflow checks, and which takes much longer to build. A `dev` build keeps debug assertions, and an integer overflow panics in it and wraps in `release`. Don't build or test on `release` to iterate. While iterating on a change, run only the tests it touches: a unit test by its name, and a smoke test by its node ID. Run the full unit and smoke suites once the change is done.

`dev.py` in the repository's root is the entry point for these commands. Each subcommand prints the command it runs, runs it in the repository's root with the arguments after the subcommand passed on (`check` takes none), and exits with its exit status, or, where the command can't start, with 127 where it isn't found and 126 otherwise:

| Command | Runs |
| --- | --- |
| `python3 dev.py build [cargo args]` | `python3 scripts/lore-crate-flags/cargo.py build [cargo args]` |
| `python3 dev.py unit [cargo args]` | `python3 scripts/lore-crate-flags/cargo.py unit [cargo args]` |
| `python3 dev.py smoke [pytest args]` | `python3 scripts/build-both.py --smoke -- [pytest args]` |
| `python3 dev.py test [pytest args]` | `python3 scripts/build-both.py --unit --smoke -- [pytest args]` |
| `python3 dev.py clippy [cargo args]` | `python3 scripts/lore-crate-flags/cargo.py clippy [cargo args]` |
| `python3 dev.py cargo-check [cargo args]` | `python3 scripts/lore-crate-flags/cargo.py check [cargo args]` |
| `python3 dev.py check` | `cargo +nightly fmt --all -- --check`, `python3 scripts/lore-crate-flags/cargo.py clippy --all-targets --config 'build.warnings="deny"' -- -D warnings --no-deps` (the lint the pre-commit hook `.pre-commit-clippy.py` runs) and `python3 scripts/workspace-hack/generate.py --check`, each whether or not one before it failed; it fails where one fails |
| `python3 dev.py fmt [cargo fmt args]` | `cargo +nightly fmt --all [cargo fmt args]` |

`smoke` and `test` drop a leading `--` from the arguments, so `python3 dev.py test -- -n 16` and `python3 dev.py test -n 16` pass the same options to pytest. `scripts/build-both.py`'s own options, such as `--jobs`, `--timings` and `-v`, need `python3 scripts/build-both.py` run directly. On Windows, run `python dev.py`. Another cargo command, such as `cargo test` by test binary, runs through `python3 scripts/lore-crate-flags/cargo.py` itself.

```bash
# One unit test, in whichever test binary of its package holds it
python3 dev.py unit -p lore-telemetry -- observe::result::can_observe_success_no_callback --exact

# One unit test, or the tests a name matches, by its test binary
python3 scripts/lore-crate-flags/cargo.py test -p lore-telemetry --test unit observe::result::can_observe_success_no_callback

# One test of lore-client or lore-server, from the package that holds their tests
python3 scripts/lore-crate-flags/cargo.py test -p lore-server-tests --test unit topology::

# One smoke test: the build of both suites, then the test, against the binaries built with the unit tests' features in target/debug
python3 dev.py smoke -- "scripts/test/<file>.py::<test>"

# The full unit and smoke suites: one build for both, then both suites
python3 dev.py test

# The full unit suite, its test binaries in parallel
python3 dev.py unit
```

`python3 scripts/lore-crate-flags/cargo.py` runs the cargo command after it with the workspace's crates compiled through a compiler wrapper, which builds them fastest cold and about as fast after an edit, as [The fastest `dev` builds](#the-fastest-dev-builds) describes. Without it, each command builds as plain cargo does, more slowly.

Without `--test`, the test name goes after `--`, as in the first command. With the name before `--`, cargo also builds the package's library as a test, whatever `[lib] test = false` says. That build compiles the crate a second time, and in `lore` it fails to link.

One build serves both suites, and local iteration uses it. The unit tests' build, `cargo test --no-run`, builds every crate with its test hooks, the `test-util` features that the crates' dev-dependencies turn on. `cargo smoke-binaries`, an alias in `.cargo/config.toml`, builds `lore`, `loreserver` and `liblore` into `target/debug` with those same features, and builds no test target: it names each crate's `test-util` in `--features`, and a crate's `test-util` turns on the features of its dependencies that its tests turn on. So cargo makes the same crate builds as the unit tests' build: after it, the alias compiles only `lore-capi` and the two binaries' crates, and links the binaries and the library, `liblore` both shared and static; the [workspace-hack check](#one-feature-set-for-every-command) fails where it would build a crate otherwise. A smoke run alone is `python3 dev.py smoke`, which runs `python3 scripts/build-both.py --smoke`, with the suite's options after `--`: it runs the unit tests' build too, which after an edit also compiles the unit tests of the crates the edit reaches, and ends the run where one doesn't compile. A test build alone writes no `lore` or `loreserver` (see [A crate that holds a smoke binary keeps its tests in a package of their own](#a-crate-that-holds-a-smoke-binary-keeps-its-tests-in-a-package-of-their-own)). The smoke tests run these binaries, test hooks included, which [Test points stay inert unless a test arms them](#test-points-stay-inert-unless-a-test-arms-them) keeps from changing what they do. A plain `cargo build` builds without test hooks, as the binaries that ship are built, which the workspace-hack check enforces: it is a variant of its own, whose crates cargo keeps beside the other's in the same target directory, so switching between them compiles no crate again. `liblore`, whose file in `deps` carries no hash, and on Windows each executable, is one file for both variants. On x86-64 Linux cargo links `liblore` again at each switch, 1.1 to 1.7 s on the machine below, so the file is the last build's, and a `liblore` used outside the smoke suite is of the variant built last; other platforms weren't measured. `scripts/build-both.py` doesn't rely on it: before it runs the alias it removes each such file built without `test-util`, and after it checks that the binaries and `liblore` it hands the smoke suite were built with `test-util`. It runs the smoke suite with `LORE_SMOKE_EXPECTS_TEST_UTIL` set, and the suite then checks the same mark, once, as its session starts, on the `lore`, `loreserver` and `liblore` it resolved, whichever option or variable named them, and ends the session where one lacks it. The suite doesn't guard against a build in another terminal that replaces one of them while it runs. To use a plain `liblore` again after the alias, build it with `cargo build` last. Nothing documented builds the alias into `target/release`.

Cargo locks the profile's directory of a target directory, `debug` for `dev`, for the whole of a build, so in one target directory a second build waits for the first. `cargo check`, `cargo clippy` and an editor's rust-analyzer use the `debug` directory too, so each waits for a build there, and a build waits for it. Give the editor a target directory of its own, as rust-analyzer's `rust-analyzer.cargo.targetDir` setting does.

`scripts/build-both.py` runs the two builds in turn, with `-j` from `--jobs` where given. `--unit` then runs `cargo unit`, which runs the test binaries of the unit tests' build, and `--smoke` runs the smoke suite against the binaries, with the options after `--`, such as `-- -n 8 -k <expression>`. A test file or node ID among them, such as `-- "scripts/test/<file>.py::<test>"`, runs in place of the whole suite.

`--lore-client-binary` and `--lore-server-binary` take `debug`, the default, `release` or a path. `debug` and `release` look in that directory of the target directory that `cargo metadata` reports from the repository's root, as the script does: `target`, unless `CARGO_TARGET_DIR`, `CARGO_BUILD_TARGET_DIR` or a `build.target-dir` in a cargo configuration file names another. The smoke tests of the C API load `liblore` from the path `LORE_LIBRARY_PATH` names, else from beside the client binary the run uses, and skip without it. They load it in a driver process of their own, `scripts/test/lore_ffi.py`. `liblore` holds initial-exec TLS, so a process that loads it after it starts must fit its whole TLS block in the static TLS glibc keeps for that. So each crate keeps its `test-util` thread-locals behind one thread-local, made only when a test arms or reads a test point, and its task-locals behind one task-local, and `test_liblore_tls.py` fails where the TLS block of the `liblore` under test exceeds an absolute budget, 1,072 bytes whatever features the library is built with, and, in a run of `scripts/build-both.py`, where the library wasn't built with `test-util`.

A plain `cargo build` builds the binaries into `target/debug` without test hooks, and links `liblore` again over the other variant's, and the smoke suite run directly with its defaults runs them, outside the check of the one-build workflow:

```bash
cargo build
uv run pytest scripts/test/
```

GitHub's change-request smoke job uses these defaults, after `cargo smoke-binaries`. The other CI smoke jobs don't: they pass `--lore-client-binary` and `--lore-server-binary` the paths of the binaries in their own build's directory.

`cargo unit`, an alias in `.cargo/config.toml` for the workspace's `lore-test-launcher`, takes the options and test name filter of `cargo test`, and the options after `--` of the test binaries, and builds as `cargo test` builds, on `dev` unless its options name another profile, such as `cargo unit --release`. It then runs the test binaries in parallel, longest first, within one budget of test threads (`RUST_TEST_THREADS`, else the processors) shared out among the binaries running at once, while cargo runs the doc tests, each in a process of its own as under `cargo test`. It runs every binary whether or not another failed, as `cargo test --no-fail-fast` does, prints each binary's output whole, then each failed test with the command that runs it again, and exits as `cargo test` does. `cargo test` runs the same tests, one binary after another. The launcher's documentation in `lore-test-launcher/src/lib.rs` covers its environment variables and the files it keeps in `<target dir>/debug/test-launcher/` for `dev`: each binary's output in the last run, its wall time, which orders the next run, its run profile, the record of its last run of every test, which shares out the next run's threads, the report of the run, and the lock a run holds while it uses them, so a second run in the same target directory waits for the first. Outside CI, each run also adds the wall times and run profiles it measured to a copy in the user's cache directory, one for each target and profile, and takes from it those of the binaries its target directory has none for, so the first run in a new target directory is scheduled as a later one is. A binary's run profile holds the thread-seconds its tests ran and its tail, from the times of its result lines, so a binary whose longest tests set its wall gets no more threads than those tests and the threads that run the rest of its work within a tenth of its tail, and one that got no faster with more threads gets at most its earlier threads for up to the next five runs, while its tests stay the same.

#### Limits on what runs at once

`CARGO_BUILD_JOBS` and `RUST_TEST_THREADS` limit what one command runs at once, unless an option such as `-j`, `-n <number>` or `--jobs` gives a number. With them unset, cargo and `cargo unit` count the CPUs available to the process, and `-n auto` and the stress runners those of its affinity, whatever its CPU quota. `LORE_MAX_THREADS` limits each process that runs Lore, and takes precedence over `lore --max-threads`.

| Variable | What it limits |
| --- | --- |
| `CARGO_BUILD_JOBS` | Builds: the jobs of a cargo command |
| `RUST_TEST_THREADS` | Unit tests: the test threads of a `cargo unit` run, over all its test binaries |
| `RUST_TEST_THREADS` | Smoke tests with `-n auto` or `-n logical`: the xdist workers, unless `PYTEST_XDIST_AUTO_NUM_WORKERS` is set |
| `RUST_TEST_THREADS` | The stress runners `scripts/state-stress/stress.py` and `scripts/renumber-stress/stress.py`: the processes at once, an eighth of it and at least one |
| `LORE_MAX_THREADS` | The threads of Lore's pools. `cargo unit` shares it out among the test binaries running at once, at least 16 each, or the limit where lower |

#### The fastest `dev` builds

`python3 scripts/lore-crate-flags/cargo.py <cargo arguments>` runs a cargo command with the workspace's own crates compiled through the compiler wrapper `scripts/lore-crate-flags/lore-crate-flags.rs`, with the options that the builds of CI's change-request validation give them, compiling the same wrapper from the checkout. The options, and why, are listed in one place, the wrapper's doc comment. Build through it, cold and while iterating: `python3 dev.py build`, which runs `python3 scripts/lore-crate-flags/cargo.py build`, for the binaries and libraries, and any cargo command of this page as `python3 scripts/lore-crate-flags/cargo.py <its arguments>`. `scripts/build-both.py` builds, and runs `cargo unit`, through it. [ADR-00077](../decisions/00077-release-builds-for-development-compile-lore-s-crates-through-compiler-wrapper.md) records the decision.

Measured on x86-64 Linux with 44 processors and rustc 1.99.1, as medians of three or more runs with the arms alternating, on a shared machine, with incremental compilation as the profile sets it, on a profile with the settings `dev` has. A cold build rebuilds every workspace crate, its dependencies already built; an edit changes one line in a function body:

| Build | Plain | Through the wrapper |
| --- | --- | --- |
| `cargo build`, cold | 271 s | 155 s |
| The unit suite's build, `cargo test --no-run`, cold | 356 s | 186 s |
| `cargo build` after an edit in `lore-revision` | 25 s | 25 s |
| `cargo build` after an edit in `lore` | 8.0 s | 8.4 s |
| The unit suite's build after an edit in `lore-revision` | 31 s | 29 s |
| The unit suite's build after an edit in `lore` | 11 s | 8.3 s |
| The unit suite's run, `cargo unit` once built | 50 s | 67 s |

On `dev`, on the same machine, with other work running on it, `python3 scripts/build-both.py` built both suites' needs from an empty target directory in 209 s at 44 jobs, 245 s at 16 and 378 s at 8, into 17 GiB, and after a comment line added to a source file of `lore-revision` in 29 to 31 s, the binaries' link 2 s of it. Two builds of the smoke binaries apart from the unit tests', at once in two target directories, took 221, 293 and 506 s cold, into 22 GiB, compiled 752 units rather than 400, and 28 to 29 s after the edit.

A full run of the unit suite takes longer through the wrapper, whose builds run CPU-bound code slower, as below. The build time it saves outweighs that, cold above all. While iterating, run only the tests a change touches.

Keep the profile's settings. With 8 code generation units for `lore-revision` and `lore`, cold builds through the wrapper took 122 s and 188 s, and builds after an edit 1.7 to 2.2 times as long (46 s and 52 s after the edit in `lore-revision`). With `CARGO_INCREMENTAL=0`, a cold `cargo build` took 122 s but the unit suite's build no less (189 s), and every build after it is cold.

The script compiles the wrapper with `rustc` the first time and after each change to its source. It runs cargo in the repository's root, so a command without `-p` builds the whole workspace wherever it starts, with the wrapper named as both `RUSTC_WRAPPER` and `RUSTC_WORKSPACE_WRAPPER`, and hands each compile on to the compiler wrapper cargo would otherwise use, such as sccache, which `RUSTC_WRAPPER`, `CARGO_BUILD_RUSTC_WRAPPER` or `build.rustc-wrapper` names, in a configuration file or a `--config` option of the command. A command that already has a workspace wrapper, which `RUSTC_WORKSPACE_WRAPPER`, `CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER` or `build.rustc-workspace-wrapper` names, ends with an error that names it, since the script's wrapper would replace it, but for `cargo clippy`, whose driver replaces it either way. The dependencies compile as in a plain build, and the two share them. Cargo keeps the workspace's crates built through the wrapper apart from those of a plain cargo command, so switching between the two rebuilds neither. A change to the wrapper's source builds them again, and so does a change between an inner wrapper that is sccache and one that isn't, which names the wrapper `sccache` so that the `cc` crate's compiles reach sccache through it. A plain `cargo build` and `cargo unit` build without the wrapper.

The lint and the type check run through the script too: `python3 dev.py clippy [cargo args]` and `python3 dev.py cargo-check [cargo args]`. `python3 dev.py check` and the pre-commit hook run one lint, `LINT` in `dev.py`, so that a run of either leaves the other nothing to lint; `--config build.warnings="deny"` changes no unit, so it shares its units with a lint without it. `cargo clippy` names its driver as the workspace wrapper in place of the script's wrapper, which, as `RUSTC_WRAPPER`, hands each member's compile to the driver with its options. Cargo hashes no `RUSTC_WRAPPER` into a unit, so a lint through the script and a plain one share every unit: after one, the other compiles nothing. A lint and a type check compile each crate's metadata alone, in units of their own, beside a build's: they reuse a `dev` build's units built for the host alone, its build scripts and procedural macros, and no build reuses theirs. A lint reuses the dependencies' host units, and compiles the members' again under its driver. A type check through the script also reuses the members' host units, which a plain `cargo check` compiles again. A lint and a type check share the dependencies' metadata. A lint of another feature or test target, as below, compiles again the crates whose features it changes, and the crates above them. The State's scenarios below build plainly: built through the wrapper, `lore-revision`'s ran 406 to 420 s rather than 87 s, while the wrapper saved 66 to 72 s of their build after an edit (73 to 79 s rather than 145 s). The State stress suite, `scripts/state-stress/stress.py`, builds plainly too: built through the wrapper, its harness completed 28 to 33% fewer runs in a one-minute chaos campaign. The store stress suite, `scripts/store-stress/stress.py`, whose run wasn't measured through the wrapper, builds plainly as well.

Measured on the machine above, single runs, each arm in one target directory in this order: `python3 dev.py build`, `python3 dev.py unit`, `python3 dev.py check`, the hook's lint, the builds (`--no-run`) and lints of the sections below, `cargo check` and the stress builds, which the rows leave out. The rows after an edit, one line changed in a function body of `lore-revision`, repeat the sequence from `python3 dev.py check`. Units are the compiles cargo ran:

| Command | Plain | Through the script |
| --- | --- | --- |
| `python3 dev.py check` | 159 s, 426 units | 118 s, 426 units |
| The lint of `lore-revision` with `state-stress`, below | 119 s, 14 units | 77 s, 14 units |
| `cargo check` | 93 s, 66 units | 50 s, 57 units |
| `python3 dev.py check` after an edit | 61 s, 47 units | 64 s, 47 units |
| `cargo check` after an edit | 23 s, 12 units | 24 s, 12 units |

A build through the wrapper runs CPU-bound code slower than a plain build: the wrapper's doc comment says why. Measure run time, allocations or memory copies, such as for [async-futures.md §10](async-futures.md#10-measurement-and-tests) and [Instruction counts](#6-instruction-counts), on binaries a plain build built: run those scripts outside the script, with neither `RUSTC_WRAPPER` nor `RUSTC_WORKSPACE_WRAPPER` naming the wrapper, and time binaries that a plain build built into a target directory of its own, as `cargo build --target-dir target/plain`. Both builds write `target/debug`, and a cdylib such as `liblore`, or an executable on Windows, has the same file in `deps` in both, which the build that ran last wrote.

Neither agents nor the CI of a change request build the unit suite on `release`, the shipped build's profile: that is the nightly release workflow's alone, and it may take long. Build the shipped binaries plainly, with `cargo build --release`, not through `scripts/lore-crate-flags/cargo.py`, whose wrapper would give Lore's crates its options in that build too.

When the wrapper's options change, measure the builds again, as whole builds with the arms alternating, and update the measurements above.

### The State node operations' scenarios

When a change touches the State's implementation, `lore-revision/src/state.rs` and `lore-revision/src/state/` with the node module in `state/node/`, or the scenarios of its node operations and the stress harness they share, also run those scenarios and lint them. Other changes need neither. The scenarios live in `lore-revision/tests/state_scenarios/`, and those that run the C API's verbs in `lore/tests/state_scenarios/`. They drive the node operations through scheduling hooks built into `lore-revision`, so each builds only with its package's `state-stress` feature: neither a plain `cargo test` nor the pre-commit hook's clippy reaches them, and a plain run tests the build that ships.

```bash
# The State node operations' deterministic scenarios, and their lint
cargo test -p lore-revision --features state-stress --test state_scenarios
cargo test -p lore --features state-stress --test state_scenarios
python3 dev.py clippy -p lore-revision --features state-stress --all-targets -- -D warnings --no-deps
python3 dev.py clippy -p lore --features state-stress --all-targets -- -D warnings --no-deps
```

Their scenarios explore every interleaving they can, or every one within a preemption bound, so the run takes several minutes. An exploration stops at a wall budget only to guard against a hang: an hour by default, set in seconds by `LORE_STATE_TESTS_BUDGET_SECONDS`. One that stops there fails, since its coverage is incomplete.

The scenarios cover the interleavings written for them. A change to the node operations, in `state/node/`, also runs a chaos campaign of the stress suite, which finds others: mixes of the operations run more at once than production runs them, on threads that yield at random scheduling points and on random settings, and every run is checked against the contract. `scripts/state-stress/README.md` covers its modes and options.

```bash
# A chaos campaign of the State node operations, after building the stress harness
python3 scripts/state-stress/stress.py build
python3 scripts/state-stress/stress.py chaos --minutes 30
```

### The check sweeps

`lore`'s check sweeps, `lore/tests/unit/check_sweep.rs` and the tests in `lore/tests/unit/check_sweep/`, stop each call they cover once at each place it checks for a cancel, and check the events the call delivers, how often it checks in each file, and that the process carries on. On CI's runners they take about 15 minutes on one thread, so the table marks their binary, `unit_check_sweep`, `by_hand`: `cargo test` and `cargo unit` build and run it only when `--test` names it, and CI doesn't run it. Neither does the pre-commit hook's clippy, which lints what `cargo test` builds. When a change touches a call the sweeps cover, the events it delivers, where or how often it checks for a cancel, the files its checks are in included, what it does at a cancel, or the sweeps themselves, also run them and lint them:

```bash
# The check sweeps of the C API's calls, and their lint
python3 scripts/lore-crate-flags/cargo.py unit -p lore --test unit_check_sweep
python3 dev.py clippy -p lore --test unit_check_sweep -- -D warnings --no-deps
```

### The node ID change stress suite

When a change touches a reader that falls back to the file ID to find a node's counterpart in another revision (the merge, the diff, the commit, the history weave, the delta and file history), also run the node ID change stress suite. It commits revisions whose nodes have other node IDs than in their parents, through a test point of the commit, and checks those readers against a model that never reads a node ID. Its harness is an example of `lore-revision`, run by hand: `cargo test` compiles it and runs none of it. `scripts/renumber-stress/README.md` covers its parts, modes and options.

```bash
# The node ID change stress suite: its self-checks, its matrices, its fixed seeds and a campaign,
# after building it
python3 scripts/renumber-stress/stress.py build
python3 scripts/renumber-stress/stress.py self-check
python3 scripts/renumber-stress/stress.py matrix
python3 scripts/renumber-stress/stress.py scenarios
python3 scripts/renumber-stress/stress.py campaign --minutes 30
```

### Branch and scope race tests

The unit tests cover specific interleavings of branch and scope operations (`create`, `rename`, `archive`, `restore`, `protect`) using `test_util::BranchStep` checkpoints. Exhaustive interleaving searches (full or preemption-bounded) live in `lore-revision/tests/race_orders/` and share models and fixtures with the unit tests in `lore-revision/tests/support/`. Because they run hundreds of thousands of orders, they are gated behind the `race-orders` feature and skipped by plain `cargo test`.

When changing branch or scope record writes (`lore-revision/src/branch.rs`, `lore-revision/src/branch/record.rs`, `lore-revision/src/scope.rs`) or the race tests themselves, run and lint this target:

```bash
python3 scripts/lore-crate-flags/cargo.py test -p lore-revision --features race-orders --test race_orders
python3 dev.py clippy -p lore-revision --features race-orders --all-targets -- -D warnings --no-deps
```

---

## 2. Rust unit tests

Unit tests live in the crate's `tests/unit/` directory, not in inline `#[cfg(test)]` modules. Cargo builds the directory as one test binary, or as several where a crate splits it ([below](#a-large-crate-splits-testsunit-into-several-binaries); `lore-server-tests` builds it as two, as described below), which links the library like any other user of it:

```text
lore-telemetry/
├── Cargo.toml              # [lib] test = false
├── src/
│   └── observe.rs
└── tests/
    └── unit/
        ├── main.rs         # mod observe; mod user_agent_filter;
        ├── observe.rs
        └── user_agent_filter.rs
```

```rust
// tests/unit/observe.rs
use lore_telemetry::observe::ObserveResult;

#[tokio::test]
async fn can_observe_success_no_callback() {
    // test code
}
```

An inline `#[cfg(test)]` module makes cargo compile the whole crate a second time, with `--test`. That compile produces an executable, which the build cache cannot store, so CI repeats it on every run. Tests in `tests/unit/` use the library build every other crate already shares, and the build cache serves it.

Set `[lib] test = false` in the crate's `Cargo.toml` once no inline test is left. Without it cargo still compiles the crate a second time, as an empty test harness. The setting covers the whole crate, so move all of a crate's inline modules together. Crates that still carry inline modules move them when next worked on.

### One binary, unless a test needs its own process

All tests of a unit test binary share one process, as the tests of an inline module do. A test that needs a process of its own goes in the crate's `tests/standalone/` binary: one that changes process-wide state other tests would observe, or that exercises process-level behavior such as the library's shutdown. It starts with `lore_base::own_process!()`, which a test that mounts FUSE puts after `lore_fuse::skip_without_fuse!()`. The macro runs the test in a child process of that binary that runs it alone, and the test passes or fails as the child does (`lore_base::test_util::own_process`). A test that returns a value names the value to return once the child has passed, as in `own_process!(Ok(()))`, and the macro is not for a `#[should_panic]` test. The binary's harness is the standard one, so it lists, filters and runs tests as any test binary does, and its tests run side by side, each in its own child. A module of the binary holds the tests of one concern, and its documentation says what process-wide state or behavior they need the process for. Keep these few. `lore-integration-tests`, whose suite is one test target, `integration`, keeps such tests in that target rather than in a binary of their own, and a module that holds one says so in its documentation ([ADR-00065](../decisions/00065-tests-that-need-their-own-process-share-one-binary-per-crate.md)). A test that needs its binary built differently, not only a process of its own, is a binary of its own: `lore-server-tests`' `rpmalloc_thp` builds the server binary's source in, which sets rpmalloc's configuration for every process of the binary it's built into.

Don't add a file directly to `tests/`. Every such file is another binary to compile and link against the whole workspace below the crate, and none of that is cached. A fixture shared by several modules goes in `tests/support/`, and the binary's `main.rs` declares it once, or, in a crate that splits `tests/unit/`, each root that needs it.

```bash
# One test of a crate's standalone binary, or the tests of one of its modules
python3 scripts/lore-crate-flags/cargo.py test -p lore --test standalone service_api::
```

Every process of the binary runs its constructors. A `#[ctor::ctor]` that sets process-wide state for the tests of one module returns at once unless `lore_base::test_util::own_process::runs_test_of(module_path!())` says the process runs one of them. A test that starts the binary again to run another test names it with `own_process::test_in(module_path!(), "<test>")`.

### A large crate splits `tests/unit/` into several binaries

A crate whose unit test binary bounds the cold test build, or the rebuild after an edit of one of its tests, splits `tests/unit/` along module lines into several binaries that compile in parallel, sized by what they cost to compile rather than by their lines: today `lore-revision`, in eight, and `lore`, in two. Each binary is a `[[test]]` of the crate's `Cargo.toml` with its root beside `main.rs`, which stays the root of `unit`, and each module's tests are in exactly one binary. The crate's table, `scripts/unit-test-roots/<crate>.json`, names the modules each binary holds, and `scripts/unit-test-roots/generate.py` writes the roots and the `[[test]]` entries from it. Its check refuses a table, or roots, that would declare a file holding a test in two roots, or twice in one, which runs its tests twice, or in none, which runs none of them, and a target of the crate's `Cargo.toml` outside the entries it writes whose file is in `tests/unit/`, which runs a root's tests a second time. The pre-commit hook runs the check for each crate that has a table. A binary the table marks `by_hand` gets `test = false`: `cargo test` and `cargo unit` build and run it only when `--test` names it, as `lore`'s check sweeps do.

```bash
# Write the roots and the [[test]] entries from the table, then check them
python3 scripts/unit-test-roots/generate.py lore-revision

# Check that the roots and the entries are the table's, and that each test is in one binary
python3 scripts/unit-test-roots/generate.py lore-revision --check
```

A new test goes in a module a binary already holds. A new module goes where its parent declares it: in the parent's file where the parent has one, else in the table, after which the roots are written again. A module whose own tests are in one binary and whose children are in others declares only the children no other binary holds, as `lore-revision`'s `revision.rs` and `fs/mod.rs` do.

A fixture that tests of several binaries use goes in a `fixture` child module of the module that holds it, which the module re-exports (`pub(crate) use fixture::*;`). The table lists it among the helpers, which each binary that doesn't hold the module declares, with no test of its own. A helper allows its dead code, since each binary uses a part of it. Process-wide setup, such as the `#[ctor::ctor]` that gives the tests a global directory of their own, goes in a module that every root declares.

Each binary compiles again the generic code its tests reach, the futures they await among it, so a split pays only where the binaries reach different code. Before choosing a binary count, measure at each count the cold build of the crate's unit test binaries and the rebuild after an edit of one test, at the build job counts developers and CI use: `scripts/unit-test-roots/sweep.py` writes the roots from a table of each count and measures both, building through the compiler wrapper as [The fastest `dev` builds](#the-fastest-dev-builds) describes. Run one test by its binary (`--test unit_stage`), or let `cargo unit -p <crate> -- <name>` find it in the binaries that don't run by hand.

### A crate that holds a smoke binary keeps its tests in a package of their own

Cargo builds a package's binaries along with its integration tests, with the test build's features, into the same `target/debug/` as the normal build. So the tests of `lore-client`, which holds `lore`, and of `lore-server`, which holds `loreserver`, are packages of their own in the crate's `tests/` directory: `lore-client-tests` in `lore-client/tests/` and `lore-server-tests` in `lore-server/tests/` ([ADR-00067](../decisions/00067-the-tests-of-a-crate-that-holds-a-smoke-binary-are-a-package-of-their-own.md)). They reach the crate as a library, with its `test-util` feature, so a test build never builds the smoke binaries. The crate sets `autotests = false`, so that cargo doesn't take the directory's binaries for its own. A command that selects the binaries and the tests at once, such as `cargo build --all-targets`, still builds the binaries with the tests' features, as the binaries' build of [Build profile](#build-profile) does on purpose. A crate that comes to hold a binary the smoke tests run moves its tests the same way.

Name the test package to run these tests: `python3 scripts/lore-crate-flags/cargo.py test -p lore-client-tests`, or `python3 scripts/lore-crate-flags/cargo.py test -p lore-server-tests --test unit <name>` for one test. `cargo test -p lore-client` and `cargo test -p lore-server` run none of them. Each test package forwards `oodle` to its crate: `cargo test -p lore-server-tests --features oodle` runs the server's tests with Oodle, the tests of the Oodle ingress among them, and `cargo test -p lore-client-tests --features oodle` tests the client built with Oodle. A test that needs a feature of its crate is declared through a macro the crate exports with `test-util`, which expands as the crate was built, not under a `cfg` of the test package: the tests of the Oodle ingress are declared in `lore_server::cfg_oodle!`, so they compile whenever the server they link has Oodle, whichever package turned it on, `--features lore-server/oodle` included. A `cfg` of the test package would drop them without failing. A test's working directory and `CARGO_MANIFEST_DIR` are its package's, one level below its crate's.

`lore-server` has no dev-dependencies, so that building an example of it, such as the `uds-bench` the container tests run, builds it without `test-util`. An example that needs a test hook turns it on through a feature of its own that it requires: `lore-server`'s `quic-peer-bench` takes its certificates from `test-util`, and builds with `python3 scripts/lore-crate-flags/cargo.py build -p lore-server --features quic-peer-bench --example quic-peer-bench`. `lore-server-tests` turns that feature on, so that a test or clippy run of the workspace still builds the example.

`lore-server-tests` splits `tests/unit/` into two binaries that compile in parallel: `unit_grpc` (`unit/main_grpc.rs`) holds the tests of `grpc`, and `unit` (`unit/main.rs`) those of every other module. A fixture that the other binary's tests also use goes in a `fixture` child module of the module that holds it, which re-exports it, and the other binary's root declares it alone. A helper module that both binaries declare allows dead code, since each binary uses only some of its items: it starts with `#![allow(dead_code)]`, or `main_grpc.rs` declares it under `#[allow(dead_code, unused_imports)]`. Run a test of `grpc` from `--test unit_grpc`. The `#[ctor::ctor]` both binaries run is in `server_policies.rs`, which both roots declare.

### Test helpers

Put helpers that only the crate's own tests use in `tests/unit/` as well, as modules beside the tests: mocks, factories, fixtures. Their dependencies go in `[dev-dependencies]`. A `mockall::mock!` of a public trait works there as it does inside the crate.

Helpers that other crates' tests use are the exception. Another crate cannot import a module from `tests/`, so these live in the library behind the crate's `test-util` feature, as `lore_base::test_util::TempDir` does (see [Scratch space on disk](#scratch-space-on-disk)).

So is a test double that library code has to name itself, such as the type behind a variant of a closed enum. It lives in the library behind `test-util` as well, as `lore_revision::fs::filesystem_provider::test_util::TestOperation` does, and the rest of the fixture stays in `tests/unit/`.

### When a test needs something private

Look for the public way first: a trait method, a constructor, a re-export. A test that needs private access often checks an implementation detail.

When a test does need an item that is not public, make it public for tests only, behind the crate's `test-util` feature, and enable the feature from the crate's own dev-dependencies, or, for `lore-client` and `lore-server`, from those of their test packages:

```toml
[dependencies]
lore-macro = { workspace = true }

[features]
test-util = []

[dev-dependencies]
lore-foo = { workspace = true, features = ["test-util"] }
```

Mark the item with `#[lore_macro::test_pub]`. Built with `test-util`, the item is `pub`, and so are a struct's fields. Built without it, the item is exactly as written. It applies to functions and methods, structs, enums, constants, `static` items, type aliases, and traits. Put it first among the item's attributes, above any `#[derive]`:

```rust
// lore-storage/src/local/immutable_store/info.rs
#[lore_macro::test_pub]
const INFO_MAGIC: u32 = u32::from_le_bytes(*b"IS_I");

#[lore_macro::test_pub]
#[repr(C)]
#[derive(Debug, IntoBytes, FromBytes, Immutable)]
pub struct ImmutableStoreInfo {
    magic: u32,
    version: u32,
    pub next_group_index_to_migrate_oodle: i32,
}
```

When a test needs read access or a wrapper rather than a wider item, add one gated `test_util` child module beside the private items instead. A child module sees its parent's private items, and an inherent `impl` may live anywhere in the crate, so accessors, constructors, and wrappers all fit in it and the production code stays as it is:

```rust
// lore-credential/src/token_store.rs
#[cfg(feature = "test-util")]
pub mod test_util {
    use super::IdentityToken;
    use super::TokenStoreError;

    impl IdentityToken {
        pub fn user_id(&self) -> &str {
            &self.user_id
        }
    }

    pub fn seal_token(key: &[u8], user_token: &str) -> Result<String, TokenStoreError> {
        super::seal_token(key, user_token)
    }
}
```

To make a private module public, switch its declaration. The attribute cannot do this, because it does not apply to a module declared in its own file. A module that already has a `cfg` keeps it in both declarations:

```rust
#[cfg(not(feature = "test-util"))]
mod internals;
#[cfg(feature = "test-util")]
pub mod internals;

#[cfg(all(feature = "oodle", not(feature = "test-util")))]
mod oodle_migration;
#[cfg(all(feature = "oodle", feature = "test-util"))]
pub mod oodle_migration;
```

`cfg(test)` is set only when cargo compiles the crate itself as a test. The tests in `tests/unit/` link the library as built normally, so a `#[cfg(test)]` item or a `#[cfg_attr(test, ...)]` in library code is not there for them. When moving inline tests out, change each one to `feature = "test-util"`.

Used this way the feature adds access and nothing else: wider visibility, accessors, constructors, and wrappers over code that already exists. Helper code stays in `tests/unit/` and its dependencies in `[dev-dependencies]`. The builds that ship never see the feature: cargo applies a dev-dependency's features only to builds that include the dev-dependencies. The binaries a local build gives the smoke suite do (see [Build profile](#build-profile)). Don't make an item `pub` unconditionally for a test. It becomes API other crates can reach, and the compiler stops reporting it once it falls out of use.

A crate may stop or fail its own code at a test point, so that its race tests run in every unit run. Make the point a call under `#[cfg(feature = "test-util")]` that returns at once unless a test armed it. lore-storage's `park_packfile_write` and `park_store_write`, and lore-revision's `test_util::BranchStep`, are such points. Put the scheduling points that the State's node operations need under `state-stress` instead, as the scenarios above describe.

#### Test points stay inert unless a test arms them

`test-util` must not alter behaviour when not exercised in unit or integration tests. The smoke binaries of a local build carry it, so a binary built with it and run with nothing armed must do what one built without it does. With nothing armed, an item behind `test-util`:

- reads no environment variable, file or setting, and changes no default, constant, limit, log line or metric;
- takes no lock and does no read-modify-write: it checks a flag or a count of what tests armed with one atomic load, or one read of a thread-local or task-local, and returns. A thread-local whose value has a destructor registers it at its first read on a thread, which in glibc allocates and takes a lock once for the thread. A dependency's test feature that a crate's `test-util` turns on, such as tokio's `test-util`, which locks its clock as the runtime parks, may cost such work where it changes no result;
- keeps no record that grows: a counter or log a test reads counts only what a test asked it to count, such as the directories or repositories the test names before it acts;
- doesn't replace a type the code runs with, such as a client with its mock.

A check that the tests of an area rely on without arming it, such as the store lock's count of the operations a span covers, which fails a span that ends while one runs, runs only in a process that has armed the checks only tests run (`lore_base::test_util::arm_test_checks`): making a `TempDir` or `TempFile` arms them, and a process a test starts that makes neither, such as a store client of the multi-process store tests or the store stress harness, calls it as it starts. No shipped binary does.

### One feature set for every command

Cargo picks features per command, over the packages the command selects, and a dependency built with other features gives every crate above it another identity hash (`-C metadata`): the next command compiles them all again. So each crate's `Cargo.toml` ends with a generated dev-dependency section that turns on, for every dependency of its own test build, the features the workspace's `cargo test` turns on, the workspace crates' `test-util` among them. `lore-client` and `lore-server` get none, since they keep no dev-dependencies (see *A crate that holds a smoke binary keeps its tests in a package of their own*); `lore-client-tests` and `lore-server-tests` get it. `cargo test -p <crate>` then reuses what the full suite built, and the other way round. The section changes no normal build: dev-dependencies reach only builds that include them. The generator leaves off each feature that a crate's tests need off, which `TESTS_KEPT_OFF` in `scripts/workspace-hack/generate.py` lists, with the reason for each. The generator reads each crate's test build without features, so no generated section aligns the suite of `lore-integration-tests`, which is behind `integration_tests`: `cargo test -p lore-integration-tests --features integration_tests` compiles its dependencies separately from the full suite's build.

`lore-workspace-hack` does the same for the dependencies compiled for the host (build scripts, procedural macros and what they use), which a dev-dependency can't reach: its build-dependencies list each of them with the union of the features the commands turn on. `lore-client` and `lore-server` depend on it, and every other crate's generated section names it, so the binaries' build alone, `cargo build` and every test build compile the host dependencies with one feature set. A host library's features change what a build script or procedural macro can call, not the code it emits. A procedural macro's own features can change the code it emits, so the generator aligns them only where `PROC_MACRO_ALLOWED` names the feature and why the emitted code behaves the same. The crate's dependencies also turn on, in the binaries' build alone, a target feature that `cargo build` turns on and that changes no code, as `TARGET_ALLOWED` says for each. A feature the generator leaves alone, it lists. [ADR-00068](../decisions/00068-one-feature-set-per-dependency-through-a-workspace-hack-crate.md) records the decision and its cost.

So `cargo build` builds the same `lore` and `loreserver` as `cargo build -p lore-client -p lore-server --bin lore --bin loreserver`, which builds the binaries alone, where both run through the compiler wrapper's script, as [The fastest `dev` builds](#the-fastest-dev-builds) describes, or both without it. The generator also fails where either command builds a package with a `test-util` feature (`TEST_HOOKS`), so that the binaries that ship, which build the same packages with the same features, carry no test hooks.

A generated section isn't a declaration: it holds for x86-64 Linux only and changes when the generator runs again. A test names every crate it uses in its crate's `[dev-dependencies]`, even one the generated section lists.

The sections are for x86-64 Linux, where the generator runs; on another platform they're inactive, and the commands resolve features as cargo does without them. After changing a dependency or a feature, or updating `Cargo.lock`, regenerate the sections on x86-64 Linux and check them. The check generates the sections afresh in a copy of the workspace, fails where a manifest differs, and writes nothing. The pre-commit hook `workspace-hack`, which CI runs, runs it:

```bash
python3 scripts/workspace-hack/generate.py
python3 scripts/workspace-hack/generate.py --check
```

### Awaiting `lore`'s dispatch and the service's run

A test binary compiles again every future it awaits, spawns or blocks on, and every future that future awaits inline, down to the first one boxed as `dyn Future` behind a function that is neither generic nor inlined. A test of `lore` takes the futures below in their boxed form, from the `test_util` module beside each under `lore`'s `test-util` feature, which is compiled once, in `lore`:

| Future | Boxed form | Reaches |
| --- | --- | --- |
| `lore::call_delegation::dispatch_command` | `lore::call_delegation::test_util::dispatch_command_boxed` | The relay to the Lore service and every command's handler |
| `lore::remote::message::MessageToServer::invoke` | `lore::remote::message::test_util::invoke_boxed` | Every command's handler |
| `lore::service::run` | `lore::service::test_util::run` | The service's start-up and shutdown |
| `lore::service::set_external_directory_until` | `lore::service::test_util::set_external_directory_until` | The move of the external directories, generic over its termination |

---

## 3. Rust async tests

**Frameworks:** `tokio`, `mockall`, `async-trait`

In `lore-revision` and the crates that depend on it, every async test of code that relies on its caller to set `LORE_CONTEXT`, directly or through the code it calls, runs its body in `LORE_CONTEXT.scope()`. The code under test then has the execution context it has in production:

```rust
#[tokio::test]
async fn test_example() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            // test code
        })
        .await;
}
```

Only those crates can build an `ExecutionContext`, the type of the value `LORE_CONTEXT` carries in production, since `lore-revision` defines it.

### A test awaits its body in its own task

A `lore-revision` unit test awaits its body in its own task. Helpers that run a test's body, such as `in_execution` or `run` in `tests/unit/revision/instance.rs`, await it in the test's task too. The test or helper passes the scoped body to `in_place` in `tests/support/helper.rs` and awaits the future it returns. A production entry point spawns the body (see [Task spawning](tasks.md#server-crate-lore-server)). A test needs the scope but not a separate task, so it doesn't spawn the body. At every spawn, the compiler must prove that the body's whole future is `Send`. For the large futures of a merge, a branch switch or a commit, these proofs account for most of the cost of checking the crate's unit test binaries. `in_place` boxes the body to keep it out of the future that awaits it. With a large body, the awaiting future would otherwise exceed clippy's `large_futures` limit. A helper that runs a test's body doesn't require the body to be `Send` or `'static`. A test spawns its body and immediately awaits the handle only when it tests the spawn itself, such as whether a spawned task inherits the caller's execution context. Tasks that a body spawns to run beside it, such as racing operations or parallel cases, are still spawned (see [ADR-00071](../decisions/00071-a-test-awaits-its-body-in-its-own-task.md)).

### Test independence

Tests MUST be independent and isolated. Avoid:

- **`#[serial]`** — Forces sequential execution, indicating shared mutable state.
- **Test dependencies** — Tests that rely on other tests running first.

If you find yourself needing `#[serial]`, refactor the test to:

1. Create isolated test fixtures and state per test.
2. Use unique identifiers (for example, random repository names or unique temp directories).
3. Mock shared resources instead of using real shared state.

```rust
// Anti-pattern: shared state requiring serial execution
#[tokio::test]
#[serial]  // DON'T DO THIS
async fn test_with_shared_state() { ... }

// Preferred: isolated test with unique fixtures
#[tokio::test]
async fn test_with_isolated_state() {
    let test_repo = test_store_create();  // Creates unique test repository
    // Test uses only this isolated state
}
```

**Key files:**

- `lore-revision/tests/support/helper.rs` — `test_store_create()`, `setup_test_execution()`, `in_place()`.
- `lore-revision/tests/standalone/` — Tests that need a process of their own, each run in a process of its own.
- `lore-integration-tests/` — Tests against real infrastructure, without mocking

### Scratch space on disk

`lore_base::test_util::TempDir`, and `TempFile` for a single file, are the only
way a test asks for scratch space on disk. Both are behind lore-base's
`test-util` feature, which the crates that need it enable from their
dev-dependencies:

```toml
[dev-dependencies]
lore-base = { workspace = true, features = ["test-util"] }
```

```rust
let dir = TempDir::new("my-test-");       // <temp>/my-test-A1b2C3d4
std::fs::write(dir.child("data.bin"), b"...").expect("write");

let file = TempFile::with_contents("my-test-", b"payload");
some_api(file.path());
```

The name carries a random suffix, so two tests — or two runs on one machine —
never share a directory, and removal happens in `Drop`, so it happens whether
the test passes or fails an assertion.

**Do not** build a path under `std::env::temp_dir()` by hand, and **do not**
remove a directory on the last line of a test body: a failing assertion panics
before reaching that line, so the run that most needs its output is the one that
leaks it.

**Return the guard, never a path derived from it.** A helper that ends
`temp.path().to_path_buf()` drops the guard on return and deletes the directory
its caller is about to read. Hand back the `TempDir` and let the caller hold it:

```rust
fn fixture() -> (TempDir, PathBuf) { ... }   // correct
fn fixture() -> PathBuf { ... }              // deletes the directory on return
```

Set `LORE_KEEP_TEST_DATA=1` to keep the directories rather than remove them —
the Rust equivalent of the smoke tests' `--keep-test-data`. The prefix is all
there is to identify one afterwards, so give it the test's name wherever several
tests in a module would otherwise share it.

Set `LORE_TEST_STORES_ON_DISK=1` to put the stores of `lore-revision`'s test
fixtures on disk, in each repository's `.lore` directory. Without it these
fixtures keep a repository's stores in memory, while its working tree and
`.lore` directory stay on disk: `test_repository_create` and `with_fixture`,
`committed_repository`, the `revision` tests' `run`, and the fixtures of
`diff3_streaming` and `merge_metadata_inherit`. With it,
`committed_repository` and `run` do what `committed_repository_on_disk` and
`run_on_disk` do, and the others run on the on-disk stores the repository is
created with. A test that can't run on those stores keeps the stores it passes
through `test_repository_create_over_stores`, whose documentation gives the
reasons, while its creation still opens stores on disk. No CI run sets it: run
the unit suite with it by hand, `LORE_TEST_STORES_ON_DISK=1 cargo unit`, to
cover the on-disk store path with these tests too.

A test that moves the external root needs its global directory and its targets on one volume, outside any Lore working tree, on a file system the move reads as local and durable. It makes them in the base `lore_io::test_util::verified_scratch_base` finds, through `verified_temp_dir` in `lore-revision/tests/support/helper.rs`, or with the `verified_volume` marker in the smoke tests: the system temp directory where it qualifies, else the build's temp directory, else `lore-test-scratch` beside the outermost working tree that holds the build. The last lies outside pytest's base temp directory, so the session sweep doesn't reach it: the process that chose it removes it once empty as it exits, a Rust test binary only on Unix. Where no candidate qualifies, the test fails, naming each.

In the Rust tests a candidate qualifies wherever it lies outside every working tree, whatever its file system, and the base is a directory of the test process's own inside it, which the process trusts from then on through `lore_io::test_util::trust_scratch`. That arms the test point `lore_io::test_util::is_trusted_scratch`: the base reads as local, and passes the rule on a new root's parent and the rule that a root is the user's alone. The tests therefore run under any umask, on any file system that passes the capability probe of a move. A test of the locality check or of those rules uses a path outside the base: `/dev/shm` for a file system Lore hasn't verified, or a `TempDir` whose access the test sets. On Windows the process leaves its base behind, empty, as it does `lore-test-scratch`. The smoke tests run the shipped binary, which has no test point, so on Linux their candidate also has to be on a file system Lore verifies.

`tempfile` is the implementation and a dependency of `lore-base` only. Do not add
it to another crate: a second guard type is a second set of rules, and it does not
honour `LORE_KEEP_TEST_DATA`.

### Polling for async state

Poll for a condition instead of sleeping. Fixed sleeps are flaky on slow CI, wasteful on fast machines, and opaque — a failure does not say whether the timeout was wrong or the code is broken.

```rust
// BAD
sleep(Duration::from_millis(500)).await;
// GOOD
wait_for_condition(|| async { manager.session_count() == 2 }, Duration::from_secs(5))
    .await
    .expect("sessions should appear within 5 seconds");
```

Fixed sleeps are acceptable only for time-based behavior such as TTL expiry, or pauses under 20ms to let a spawned task start.

---

## 4. Smoke tests (`scripts/test/`)

**Framework:** pytest

**Requirement:** All Lore CLI commands must have smoke test coverage. When adding a new command, add corresponding tests to `scripts/test/`.

### Key files

| File | Purpose |
| --- | --- |
| `conftest.py` | Fixtures and server management |
| `lore.py` | `Lore` wrapper class for the CLI |
| `error_types.py` | Exception mapping from CLI output |

### Fixtures

- `new_lore_repo` — Creates a new test repository.
- `scratch_dir` — Hands out a path beside the repositories for the test to create
  something at: a shared store, a path to clone into, a moved instance.
- `lore_executable_path` — Path to the Lore client binary.
- `auto_lore_local_server` — Auto starts the server for the session.

### Test data is removed as the run goes

A full run writes about ten gigabytes, so nothing is kept once it is no longer
needed. Cleanup is in two layers:

1. **Per test.** `new_lore_repo` removes every repository it handed out and
   every repository those went on to clone; `scratch_dir` removes every path it
   handed out; `global_dir_name` removes the isolated global config and the
   shared stores under it. All of this runs whether the test passed or failed.
   A server built inside a test or a class fixture through
   `generate_server_config` is removed at that same scope, after the fixture
   that launched it has stopped it. An autouse fixture removes the per-test
   `tmp_path`, which pytest itself only removes under the `failed` policy and
   then only for tests that passed.
2. **Per session.** `_SessionCleanup` in `lore_server.py` empties basetemp once
   every worker has finished, taking the session server's root and anything a
   per-test cleanup could not.

**A test that creates files outside its repository must take `scratch_dir` and
create them at a path it hands out.** Anything written straight to
`tmp_path_factory.getbasetemp()` survives the test that made it and is only
caught by the session sweep, which is a backstop, not the guard.

Removal is best effort and never fails a test: a locked file is logged and left
to the sweep.

Pass `--keep-test-data` to keep everything on disk — repositories, stores,
server roots and the server log — when investigating a failure.

### Usage

```python
@pytest.mark.smoke
def test_commit(new_lore_repo):
    repo: Lore = new_lore_repo()
    repo.stage(offline=True)
    repo.commit("Test commit", offline=True)
    repo.push()
```

### Running with uv

Tests require Python 3.13 or 3.14. Use `uv` to manage dependencies. The one-build workflow runs the suite through `python3 dev.py smoke`, which runs `python3 scripts/build-both.py --smoke --` with pytest's options after it ([Build profile](#build-profile)):

```bash
# Install dependencies
uv sync

# Run all smoke tests with local server, against the binaries the script builds in target/debug
python3 dev.py smoke

# Run only tests marked as smoke
python3 dev.py smoke -- -m smoke

# Run smoke tests on a machine without the EpicVFS driver (skips SWFS tests)
python3 dev.py smoke -- -m "smoke and not swfs"

# Run tests in parallel (uses pytest-xdist)
python3 dev.py smoke -- -n auto

# Against external server
python3 dev.py smoke -- --disable-local-server --lore-remote-url=lore://host:port
```

`uv run pytest scripts/test/`, with the same options, runs the suite against binaries a build already wrote, and doesn't check which build wrote them: those of a plain `cargo build` in `debug` in the target directory, where a command that names no binary looks, or, with the binary options, a release build or another tree, as `--lore-client-binary release --lore-server-binary release` does.

### Command-line options

| Option | Default | Description |
| --- | --- | --- |
| `--lore-client-binary` | `debug` | Path, or `debug` or `release`: that directory of the target directory, `target` by default |
| `--lore-server-binary` | `debug` | Path, or `debug` or `release`: that directory of the target directory, `target` by default |
| `--lore-remote-url` | `lore://127.0.0.1:41338` | Server address |
| `--disable-local-server` | `false` | Use external server |
| `--disable-auto-server` | `false` | Don't auto start the server |
| `--keep-test-data` | `false` | Leave repositories, stores and server roots on disk |

### Running the SWFS tests

The mounting tests in `test_swfs.py` carry the `swfs` marker and run on Windows,
where they need two preconditions, the second of which is arranged outside the
harness and not visible from it:

1. The SWFS library, `swfs.lib`, which every x86-64 Windows build links. It is read from
   `lore-revision/native/swfs/win64` unless `SWFS_LIB_DIR` names another
   directory.
2. The `epicvfs` filesystem driver running. It installs from `EpicVFS.exe` and is
   demand-start, and the SWFS library does not start it: start it from an
   elevated session with `sc start epicvfs`. `sc query epicvfs` reporting
   `STOPPED` means the next mount will hang, as the next paragraph describes.

Without the driver a mount does not fail, it hangs: the SWFS library parks the
service process, so the client relaying to it blocks until the per-test timeout
kills the worker. A machine without the driver should deselect the tests with
`-m "smoke and not swfs"`.

The Rust tests that mount SWFS, such as those in `lore-revision/tests/standalone/swfs_freeze.rs`,
compile for Windows x86-64 only and have the same two preconditions. A machine
without the driver sets `LORE_TEST_NO_SWFS=1`, and they return at once, passing
without testing anything. A new Rust test that mounts SWFS must check
that variable before it mounts, and takes `#[serial_test::serial(swfs_mount)]` so that the
tests of the binary mount one at a time.

### Running the FUSE tests

The tests that mount FUSE run on Linux, with `/dev/fuse` open to the user running
them and `fusermount3` on `PATH`. Without either, the smoke tests in
`test_fuse.py` skip, and the Rust tests return at once, passing without testing
anything, as they do when `LORE_TEST_SKIP_FUSE` is set.

A Rust test that mounts FUSE is declared in a module named `needs_fuse`, in one of
the packages `lore_fuse::test_support::FUSE_TEST_PACKAGES` names, and starts with
`lore_fuse::skip_without_fuse!()`, which panics in a test declared anywhere else.
The filter `needs_fuse::` then selects every test that mounts, so CI runs them
alone in a container that has `/dev/fuse`:

```bash
python3 scripts/lore-crate-flags/cargo.py test -p lore-fuse -p lore-revision -- needs_fuse::
```

The FUSE tests of `lore-integration-tests` also need its `integration_tests`
feature and the services its integration tests use.

A test that writes through a shared mapping of a mount its own process serves
writes from a child process. In the test's process, the page fault waits for a
WRITE the process's own session serves while it holds the mapping's lock, and a
`fork` elsewhere in the process meanwhile keeps the session's threads from taking
a page fault, so the WRITE is never served.

### Running the machine server's container tests

The tests in `test_uds_containers.py` run a machine server with a container on
each of its sockets. They run on Linux only, and skip unless both of these hold:

- `docker` is on `PATH` and reaches the Docker daemon as the user running the
  tests.
- `LORE_UDS_CONTAINER_IMAGE` names a Docker image present locally, such as
  `ubuntu:26.04`. The suite does not pull it. The containers run the `lore` and
  `uds-bench` binaries built on the host from a read-only mount, so the image
  must be able to run them.

The tests also need the `uds-bench` example of `lore-server`, and fail without
it. The example builds only with the crate's `uds-bench` feature, so test and
clippy runs leave it out. The tests take it from `examples/uds-bench` beside the
client binary, where Cargo builds it, or from the path `LORE_UDS_BENCH_BINARY`
names. `LORE_UDS_CONTAINERS`
sets how many containers reach the machine server through `LORE_UDS_SOCKET`, 8
by default and at least 2. One more container mounts a socket without the
variable.

```bash
python3 scripts/lore-crate-flags/cargo.py build -p lore-client -p lore-server --bin lore --bin loreserver
python3 scripts/lore-crate-flags/cargo.py build -p lore-server --features uds-bench --example uds-bench
LORE_UDS_CONTAINER_IMAGE=ubuntu:26.04 uv run pytest scripts/test/test_uds_containers.py
```

The tests carry the `slow` marker and share one rig of servers and containers,
which their `xdist_group` keeps on one worker.

### Running every test through one service

`LORE_TEST_SHARED_SERVICE=1` starts one service from the build under test before
the run and stops it when the run ends. Every command of every test then runs in
that service, except in the tests that manage a service of their own through
`lore_service_runner`, which keep theirs, and in the tests marked
`runs_in_process(reason)`, whose commands stay in their own process. The
executable the relayed commands name for starting a service doesn't exist, so a
service that stops partway fails the tests that follow instead of being replaced,
the commands of a virtual instance included. Naming none would not do that: a
virtual instance's commands start a service from the `lore` that ran them.

```bash
LORE_TEST_SHARED_SERVICE=1 python3 dev.py smoke -- -m smoke -n 4
```

The service listens on a socket named for the run, with a global directory of
its own, so several runs proceed side by side. A run ended by Ctrl+C, Ctrl+Break,
SIGTERM or SIGHUP stops it as a finished run does. On Linux the kernel stops it
when the run is killed outright, as it does every service and server a test or
an xdist worker starts when that process ends. The server the workers share
outlives the worker that launched it, which can finish first: the run's cleanups
stop it, and on Linux so does the run's main process ending.

`LORE_TEST_SERVICE_SOCKET` names the socket of a service started some other way,
which the run then uses in place of starting one:

```bash
python3 scripts/build-both.py
service_dir=$(mktemp -d)
LORE_SERVICE_SOCKET=lore_service-smoke LORE_GLOBAL_PATH=$service_dir \
    LORE_AUTH_PATH=$service_dir LORE_AUTH_STORE=fallback LORE_LOG_FILE=0 \
    target/debug/lore service run &
LORE_TEST_SERVICE_SOCKET=lore_service-smoke python3 dev.py smoke -- -m smoke -n 4
```

Each call carries the test's `LORE_GLOBAL_PATH`, `LORE_AUTH_PATH` and
`LORE_AUTH_STORE`, which the service reads in place of its own, so the tests
stay isolated from each other. No process in a run uses the machine's token
store or the OS keyring: each test keeps its token store and key in its own
directory, and each worker stands in for the machine's settings and credentials
with a temporary directory of its own, so runs side by side share neither. A
call that leaves `LORE_AUTH_STORE` unset uses the secure store, never the
service's own, so the harness sets `LORE_AUTH_STORE=fallback` for every test
process. Outside a call the service reads its own paths, so start it as the
harness starts its shared service: with a directory of its own for both paths,
`LORE_AUTH_STORE=fallback` and `LORE_LOG_FILE=0`.

The commands and services that inherit the harness's environment write no log
file: the harness sets `LORE_LOG_FILE=0` where the environment doesn't set the
variable. Run with `LORE_LOG_FILE=1` to have them append to the user's log file.
A test that builds an environment of its own, such as the machine server's
container tests, doesn't inherit the setting.

### Running every test over virtual instances

`LORE_TEST_VFS` names a VFS that every repository a test creates or clones
through the harness takes where the test names none, so the suite runs over
virtual instances. The service mounts a virtual instance, so the run needs one:

```bash
LORE_TEST_SHARED_SERVICE=1 LORE_TEST_VFS=fuse python3 dev.py smoke -- -m smoke -n 4
```

A test that clones bare, untracked or as a dry run keeps that form, since a
virtual instance has no such form. A virtual instance stays mounted past the test
that made it, so the harness detaches every Lore mount below a test's directories
before removing them.

A virtual instance always uses a shared store. A repository the run makes virtual,
where the test asks for no shared store, gets a store of its own beside it
(`--shared-store-path <path>.store`). That keeps it apart from the test's other
repositories, as the store in its own `.lore` did: a branch it commits to
doesn't advance in theirs.

A test that cannot run over a virtual instance keeps the VFS it names, or none,
with `@pytest.mark.own_vfs("<why>")`. The reason names what the test does that a
virtual instance does not: it links or layers a repository, deletes or moves an
instance's directory, reads the store in a repository's own `.lore`, or asserts
what a plain status reports of an ordinary working tree, where a status on a
virtual instance always scans.

### Per-test timeout

Every test is bounded at ten minutes (`timeout` in `pyproject.toml`), and the
stack of every thread is dumped a minute before that (`faulthandler_timeout`).
Nothing else bounds a test: the helper runs the client with `subprocess.run` and
no timeout, so a client that never returns would otherwise be a run that never
returns.

A test that reaches the limit is reported as a failure and the run continues. On
Linux the test fails in place; on Windows there is no `SIGALRM`, so the worker is
killed and `xdist` reports
`worker 'gwN' crashed while running <test>` and replaces it. Either way the log
names the test and carries the stack it was stuck in.

Override with `--timeout=0` to disable, or `--timeout=<seconds>` for a run that
is legitimately slower.

### pytest markers

| Marker | Description |
| --- | --- |
| `@pytest.mark.smoke` | Smoke tests for basic functionality |
| `@pytest.mark.swfs` | Tests that need the EpicVFS driver, which is available only on Windows machines where it is installed. Deselect with `-m "smoke and not swfs"` if you don't have the driver. |
| `@pytest.mark.slow` | Slow running tests: mark a test that takes about 20 seconds or more on a CI runner. In a run on xdist workers (`-n`), with the `--dist loadgroup` that `addopts` sets, the tests marked `slow`, and the xdist groups that hold one, start first. The other groups and tests follow, those with the most tests first. A run without workers keeps the collection's order. The `--no-loadscope-reorder` that `addopts` sets for this also has a run with `--dist loadscope` or `--dist loadfile` start its scopes in collection order, not the largest first. |
| `@pytest.mark.xdist_group(name)` | Tests that share a server, a service socket or a rig, which run on one worker. A test with several of these marks is in the group their names make, sorted and joined with `_`. In a run on xdist workers (`-n`), with the `--dist loadgroup` that `addopts` sets, a group whose tests ran on more than one worker fails the run, and the summary names the group and its workers. |
| `@pytest.mark.disable_auto_server` | Tests requiring the `--disable-auto-server` flag |
| `@pytest.mark.verified_volume` | Tests that move the external root: their global directory and scratch paths go on a volume Lore verifies, outside any Lore working tree, as [Scratch space on disk](#scratch-space-on-disk) describes |

---

## 5. Load tests

Lore has a load-testing suite that exercises concurrent cloning, commit, sync, lock, and compaction workloads. It runs on internal infrastructure and isn't part of the open-source repository, so its harness and scenarios aren't documented here.

---

## 6. Instruction counts

Wall-clock benchmarks on a shared machine vary by more than the regressions worth catching on a hot path, so gate a change to the State's node operations or the C API's revision-tree verbs on instruction counts instead. `scripts/instruction-gate/gate.py <base> <change>` builds every workload of `state_bench` and `revision_tree_bench` alone in each of two checkouts, counts the user-mode instructions it retires per operation on a hardware counter, and fails a workload that costs more than 0.5% over the base. It runs by hand on a physical Linux machine, since most virtual machines expose no counter. `scripts/instruction-gate/README.md` covers its requirements, options and output, and how to find what moved.

---

## 7. Best practices

1. **Target risk, not line count** — spend test effort on business logic; leave plumbing and trivial code with few or no tests.
2. **Test every fix and every behavior change** with a test that fails without it (see [What a change tests](#what-a-change-tests)).
3. **All Lore commands must have smoke tests** in `scripts/test/`.
4. **Use `LORE_CONTEXT.scope()`** for every async Rust test in `lore-revision` or a crate that depends on it, of code that relies on its caller to set `LORE_CONTEXT`. In `lore-revision`'s unit tests, pass the scoped body to `in_place` and await it in the test's own task. Don't spawn it. See [A test awaits its body in its own task](#a-test-awaits-its-body-in-its-own-task).
5. **Keep tests independent** — Avoid `#[serial]` and test dependencies; use isolated fixtures.
6. **Poll instead of sleeping** for async state; reserve fixed sleeps for time-based behavior or sub-20ms task startup.
7. **Use the `new_lore_repo` fixture** for smoke tests, and `scratch_dir` for anything
   a test creates outside its repository — both remove what they hand out.
8. **Mark tests** with `@pytest.mark.smoke` for smoke test runs.
9. **Use `offline=True`** for operations that don't need the server.
10. **Feature-gate integration tests** that require external dependencies.
11. **Put Rust unit tests in `tests/unit/`**, with `[lib] test = false`. Put a test in `tests/standalone/`, starting with `lore_base::own_process!()`, only when it needs its own process, and reach private items only through the `test-util` feature, usually with `#[lore_macro::test_pub]`.
12. **Build and run tests on the `dev` profile**, one test or a full suite, unit and smoke alike (see [Build profile](#build-profile)).
