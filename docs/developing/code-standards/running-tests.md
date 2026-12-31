# Building and running tests

How to build Lore for development, run its tests, and run the suites that a change to some areas needs. [Testing](testing.md) says what a change tests and how to write tests.

## Build profile

Build and run tests on the `dev` profile, one test or a full suite, unit and smoke alike. It optimizes the code, and compiles incrementally and without link-time optimization, so a rebuild after an edit is short. Don't build or test on `release`, the shipped build's profile, to iterate: it takes much longer to build, and only the nightly release workflow runs the unit suite on it. A `dev` build keeps debug assertions, and an integer overflow panics in it and wraps in `release`.

Run only the tests the change touches: a unit test by its name, a smoke test by its node ID. CI runs the full unit suite and the smoke tests, but not everywhere: Epic's internal CI on Linux, macOS and Windows, and a GitHub pull request's CI on x86-64 Linux only. Neither runs the smoke tests marked `slow`. Run a touched test that your CI skips yourself, or say in the change's description why you couldn't.

`dev.py` in the repository's root is the entry point. Each subcommand prints the command it runs, runs it in the root with the arguments after the subcommand (`check` takes none), and exits with its status. On Windows, run `python dev.py`.

| Command | Runs |
| --- | --- |
| `python3 dev.py build [cargo args]` | `python3 scripts/lore-crate-flags/cargo.py build [cargo args]` |
| `python3 dev.py unit [cargo args]` | `python3 scripts/lore-crate-flags/cargo.py unit [cargo args]` |
| `python3 dev.py smoke [pytest args]` | `python3 scripts/build-both.py --smoke -- [pytest args]` |
| `python3 dev.py test [pytest args]` | `python3 scripts/build-both.py --unit --smoke -- [pytest args]` |
| `python3 dev.py clippy [cargo args]` | `python3 scripts/lore-crate-flags/cargo.py clippy [cargo args]` |
| `python3 dev.py cargo-check [cargo args]` | `python3 scripts/lore-crate-flags/cargo.py check [cargo args]` |
| `python3 dev.py check` | The format, lint and feature-section checks, three of those CI and the pre-commit hooks run, each even where one before it failed: `cargo +nightly fmt --all -- --check`, `python3 scripts/lore-crate-flags/cargo.py clippy --all-targets --config 'build.warnings="deny"' -- -D warnings --no-deps`, and `python3 scripts/workspace-hack/generate.py --check` |
| `python3 dev.py fmt [cargo fmt args]` | `cargo +nightly fmt --all [cargo fmt args]` |

Run any other cargo command as `python3 scripts/lore-crate-flags/cargo.py <cargo args>`, and `scripts/build-both.py`'s own options, such as `--jobs`, `--timings` and `-v`, with the script itself.

```bash
# One unit test, in whichever test binary of its package holds it
python3 dev.py unit -p lore-telemetry -- observe::result::can_observe_success_no_callback --exact

# The unit tests a name matches, by their test binary
python3 scripts/lore-crate-flags/cargo.py test -p lore-telemetry --test unit observe::result::

# The tests of lore-client or lore-server, from the package that holds them
python3 scripts/lore-crate-flags/cargo.py test -p lore-server-tests --test unit topology::

# One smoke test, after the build of both suites
python3 dev.py smoke -- "scripts/test/<file>.py::<test>"

# The full unit suite, its test binaries in parallel
python3 dev.py unit

# The full unit suite and the smoke tests, from one build
python3 dev.py test
```

Without `--test`, put the test name after `--`. Before it, cargo also builds the package's library as a test: it compiles the crate a second time, and in `lore` that build fails to link.

### One build for both suites

The unit tests' build turns on each crate's test hooks, its `test-util` feature. `cargo smoke-binaries`, an alias in `.cargo/config.toml`, builds `lore`, `loreserver` and `liblore` into `target/debug` with the same features, so it reuses what the unit tests' build compiled. For that, a crate's `test-util` turns on the features of its dependencies that its tests turn on, which the workspace-hack check enforces. `scripts/build-both.py` runs the two builds in turn, then the suites. Its documentation covers its options and what it checks.

- The smoke tests run binaries that carry test hooks. [Test points stay inert unless a test arms them](testing.md#test-points-stay-inert-unless-a-test-arms-them) keeps the hooks from changing what the binaries do.
- A plain `cargo build` builds without test hooks, as the shipped binaries are built. Cargo keeps its crates beside the others, so switching between the two compiles no crate again.
- `liblore`, and on Windows each executable, has one file for both. The last build wrote it: to use a plain `liblore` after `cargo smoke-binaries`, run `cargo build` last.
- `uv run pytest scripts/test/` runs every test there, the slow ones included, against the binaries already in `target/debug`, and checks for their test hooks only where `LORE_SMOKE_EXPECTS_TEST_UTIL` is set. GitHub's change-request smoke job sets it, after `cargo smoke-binaries`.
- In such a run, the smoke tests of the C API load `liblore` from the path in `LORE_LIBRARY_PATH`, else from beside the client binary, and skip without it.

Cargo locks a target directory's `debug` directory for the whole of a build, so a second build, check or lint there waits. Give your editor a target directory of its own, such as with rust-analyzer's `rust-analyzer.cargo.targetDir` setting.

### The unit suite's launcher

`cargo unit` takes the options of `cargo test`, builds as it does, and runs the test binaries in parallel within one budget of test threads: `RUST_TEST_THREADS`, else the processors. It runs every binary even where one fails, prints each failed test with the command that runs it again, and exits as `cargo test` does. It schedules by the times it recorded in earlier runs, which target directories on one machine share. A second run in the same target directory waits for the first. `lore-test-launcher/src/lib.rs` documents its environment variables and files.

### The fastest `dev` builds

`python3 scripts/lore-crate-flags/cargo.py` compiles the workspace's crates through a compiler wrapper. Use it for every development build, cold or after an edit. A cold build takes about half the time of plain cargo's, and one after an edit about the same:

| Build | Plain | Through the wrapper |
| --- | --- | --- |
| `cargo build`, cold | 271 s | 155 s |
| The unit suite's build, `cargo test --no-run`, cold | 356 s | 186 s |
| `cargo build` after an edit in `lore-revision` | 25 s | 25 s |
| `cargo build` after an edit in `lore` | 8.0 s | 8.4 s |
| The unit suite's build after an edit in `lore-revision` | 31 s | 29 s |
| The unit suite's build after an edit in `lore` | 11 s | 8.3 s |
| The unit suite's run, `cargo unit` once built | 50 s | 67 s |
| `python3 dev.py check` | 159 s | 118 s |
| `python3 dev.py check` after an edit in `lore-revision` | 61 s | 64 s |
| `cargo check` | 93 s | 50 s |
| `cargo check` after an edit in `lore-revision` | 23 s | 24 s |

Measured on x86-64 Linux with 44 processors and rustc 1.99.1, on a shared machine: the builds and the unit suite as medians of three or more alternating runs, the checks as single runs after those builds, in the same target directory. A cold build has its dependencies already built. An edit changes one line in a function body.

Code built through the wrapper runs CPU-bound work slower. Build plainly, with neither `RUSTC_WRAPPER` nor `RUSTC_WORKSPACE_WRAPPER` naming the wrapper:

- To measure run time, allocations or memory copies ([async-futures.md §10](async-futures.md#10-measurement-and-tests), [Instruction counts](#instruction-counts)). Time binaries from a target directory of their own, such as `cargo build --target-dir target/plain`.
- To run the State's scenarios and the stress suites, whose runs are CPU-bound.
- To build the shipped binaries, with `cargo build --release`.

A plain build and one through the wrapper keep the workspace's crates apart and share the dependencies, so switching between them rebuilds neither. A lint or type check compiles units of its own, which no build reuses. A lint through the script and a plain one share every unit.

Where another compiler wrapper such as sccache is configured, the script passes each compile on to it. It refuses a command that already has a workspace wrapper, except `cargo clippy`. The wrapper's options and the reasons for them are in `scripts/lore-crate-flags/lore-crate-flags.rs`, and [ADR-00077](../decisions/00077-release-builds-for-development-compile-lore-s-crates-through-compiler-wrapper.md) records the decision and what other settings cost. When the options change, measure whole builds again, with the arms alternating, and update the table.

Keep the profile's settings. Eight code generation units for `lore-revision` and `lore`, or `CARGO_INCREMENTAL=0`, shorten a cold `cargo build`, but not the unit suite's, and make each build after an edit longer.

### Limits on what runs at once

These variables limit what one command runs at once, unless an option such as `-j`, `-n <number>` or `--jobs` gives a number. With them unset, cargo and `cargo unit` count the CPUs available to the process, and `-n auto` and the stress runners those of its affinity, whatever its CPU quota. `LORE_MAX_THREADS` limits each process that runs Lore, and takes precedence over `lore --max-threads`.

| Variable | What it limits |
| --- | --- |
| `CARGO_BUILD_JOBS` | The jobs of a cargo command |
| `RUST_TEST_THREADS` | The test threads of a `cargo unit` run, over all its test binaries |
| `RUST_TEST_THREADS` | The smoke suite's workers with `-n auto` or `-n logical`, unless `PYTEST_XDIST_AUTO_NUM_WORKERS` is set |
| `RUST_TEST_THREADS` | The processes of `scripts/state-stress/stress.py` and `scripts/renumber-stress/stress.py`, an eighth of it and at least one |
| `LORE_MAX_THREADS` | The threads of Lore's pools. `cargo unit` shares it out among the test binaries running at once, at least 16 each, or the limit where lower |

## One feature set for every command

Cargo picks features per command, and a dependency built with other features makes every crate above it compile again. To keep one set:

- Each crate's `Cargo.toml` ends with a generated dev-dependency section that turns on, for every dependency of its test build, the features the workspace's `cargo test` turns on. `lore-client` and `lore-server` get none: `lore-client-tests` and `lore-server-tests` do.
- `lore-workspace-hack` does the same for the dependencies compiled for the host: build scripts, procedural macros and what they use.

After changing a dependency or a feature, or updating `Cargo.lock`, regenerate the sections on x86-64 Linux and check them. The pre-commit hook `workspace-hack`, which CI runs, runs the check:

```bash
python3 scripts/workspace-hack/generate.py
python3 scripts/workspace-hack/generate.py --check
```

- A generated section isn't a declaration. It holds for x86-64 Linux only and changes when the generator runs again, so a test names every crate it uses in its crate's `[dev-dependencies]`, even one the section lists.
- The generator fails where `cargo build` or the build of the shipped binaries turns on a `test-util` feature, so the shipped binaries carry no test hooks.

The generator prints each feature it leaves alone and why. [ADR-00068](../decisions/00068-one-feature-set-per-dependency-through-a-workspace-hack-crate.md) records the decision and its cost.

## Suites run by hand

`cargo test`, `python3 dev.py unit` and the pre-commit hooks leave these out. Run and lint the ones a change needs, and a suite the change itself edits, and report the runs in the change's description:

| A change to | Runs |
| --- | --- |
| The State: `lore-revision/src/state.rs`, `lore-revision/src/state/`, or the scenarios and stress harness of its node operations | [The State node operations' scenarios](#the-state-node-operations-scenarios) |
| A State node operation, in `state/node/` | Those scenarios, a chaos campaign of `scripts/state-stress/stress.py`, and [Instruction counts](#instruction-counts) |
| The C API's revision-tree verbs | [Instruction counts](#instruction-counts) |
| A call of `lore` that the sweeps cover: its events, the files its cancel checks are in, how often it checks, or what it does at a cancel | [The check sweeps](#the-check-sweeps) |
| A reader that falls back to the file ID to find a node in another revision: the merge, the diff, the commit, the history weave, the delta and file history | [The node ID change stress suite](#the-node-id-change-stress-suite) |
| The local stores: `lore-storage/src/local/` or `lore-storage/src/packstore.rs` | `scripts/store-stress/stress.py`, as its `README.md` describes |
| Branch or scope record writes: `branch.rs`, `branch/record.rs` or `scope.rs` in `lore-revision/src/` | [Branch and scope race tests](#branch-and-scope-race-tests) |

### The State node operations' scenarios

The scenarios, in `lore-revision/tests/state_scenarios/` and `lore/tests/state_scenarios/`, drive the node operations through scheduling hooks behind the `state-stress` feature, and explore every interleaving they can or every one within a preemption bound. They take several minutes, and build plainly.

```bash
cargo test -p lore-revision --features state-stress --test state_scenarios
cargo test -p lore --features state-stress --test state_scenarios
python3 dev.py clippy -p lore-revision --features state-stress --all-targets -- -D warnings --no-deps
python3 dev.py clippy -p lore --features state-stress --all-targets -- -D warnings --no-deps
```

An exploration that reaches its wall budget, a guard against a hang, fails, since its coverage is incomplete. The budget is an hour, or `LORE_STATE_TESTS_BUDGET_SECONDS`.

A chaos campaign finds interleavings the scenarios weren't written for. It mixes operations on threads that yield at random scheduling points, and checks every run against the contract. `scripts/state-stress/README.md` covers its modes and options.

```bash
python3 scripts/state-stress/stress.py build
python3 scripts/state-stress/stress.py chaos --minutes 30
```

### The check sweeps

The sweeps, in `lore/tests/unit/check_sweep.rs` and `lore/tests/unit/check_sweep/`, stop each call they cover once at each place it checks for a cancel. They check the events the call delivers, how often it checks in each file, and that the process carries on. They take about 15 minutes on one thread of a CI runner, so only `--test unit_check_sweep` builds and runs them.

```bash
python3 scripts/lore-crate-flags/cargo.py unit -p lore --test unit_check_sweep
python3 dev.py clippy -p lore --test unit_check_sweep -- -D warnings --no-deps
```

### The node ID change stress suite

The suite commits revisions whose nodes have other node IDs than in their parents, and checks the readers above against a model that never reads a node ID. Its harness is an example of `lore-revision`, which `cargo test` compiles and doesn't run. `scripts/renumber-stress/README.md` covers its parts, modes and options.

```bash
python3 scripts/renumber-stress/stress.py build
python3 scripts/renumber-stress/stress.py self-check
python3 scripts/renumber-stress/stress.py matrix
python3 scripts/renumber-stress/stress.py scenarios
python3 scripts/renumber-stress/stress.py campaign --minutes 30
```

### Branch and scope race tests

The unit tests cover specific interleavings of `create`, `rename`, `archive`, `restore` and `protect` through `test_util::BranchStep` checkpoints. The searches in `lore-revision/tests/race_orders/` run hundreds of thousands of orders, behind the `race-orders` feature:

```bash
python3 scripts/lore-crate-flags/cargo.py test -p lore-revision --features race-orders --test race_orders
python3 dev.py clippy -p lore-revision --features race-orders --all-targets -- -D warnings --no-deps
```

### Instruction counts

Wall-clock benchmarks on a shared machine vary by more than the regressions worth catching on a hot path. `scripts/instruction-gate/gate.py <base> <change>` instead counts the user-mode instructions each workload of `state_bench` and `revision_tree_bench` retires per operation, in a checkout of each, and fails one that costs more than 0.5% over the base. Run it by hand on a physical Linux machine, since most virtual machines expose no counter. `scripts/instruction-gate/README.md` covers its requirements and output.

## Running the smoke suite

The suite needs Python 3.13 or 3.14 and `uv`. Install the dependencies with `uv sync`. The options of pytest go after `--`:

```bash
# The tests marked smoke and not slow, against a local server and the binaries the script builds
python3 dev.py smoke

# The slow tests, which a run leaves out unless -m selects them or
# their file, directory or node ID is given
python3 dev.py smoke -- -m slow

# In parallel
python3 dev.py smoke -- -n auto

# Against an external server
python3 dev.py smoke -- --disable-local-server --lore-remote-url=lore://host:port
```

| Option | Default | Description |
| --- | --- | --- |
| `--lore-client-binary`, `--lore-server-binary` | `debug` | A path, or `debug` or `release`: that directory of the target directory `cargo metadata` reports |
| `--lore-remote-url` | The local server's, on a free port | Server address |
| `--disable-local-server` | `false` | Use an external server |
| `--disable-auto-server` | `false` | Don't start the server |
| `--keep-test-data` | `false` | Leave repositories, stores, server roots and the server log on disk |
| `--timeout=<seconds>` | `600` | Per-test limit, `0` for none |

Every test is limited to ten minutes, because nothing else limits a client that never returns. A test that reaches the limit fails with the stack it was stuck in, and the run continues. On Windows, `xdist` reports `worker 'gwN' crashed while running <test>` and replaces the worker.

Lore's commands and services write no log file in a run, since the harness sets `LORE_LOG_FILE=0` where the environment doesn't set it. Set `LORE_LOG_FILE=1` to have them append to your log file. No process in a run uses the machine's token store or keyring, so runs side by side share neither.

### Running the SWFS tests

The mounting tests in `test_swfs.py` carry the `swfs` marker and run on Windows. They need:

1. The SWFS library, `swfs.lib`, from `lore-revision/native/swfs/win64` or the directory `SWFS_LIB_DIR` names.
2. The `epicvfs` driver running. It installs from `EpicVFS.exe` and starts on demand: run `sc start epicvfs` from an elevated session.

Without the driver a mount hangs until the per-test limit. On a machine without it, deselect the smoke tests with `-m "smoke and not slow and not swfs"`, and set `LORE_TEST_NO_SWFS=1` for the Rust tests that mount, which then return at once and test nothing.

### Running the FUSE tests

The tests that mount FUSE run on Linux, with `/dev/fuse` open to the user and `fusermount3` on `PATH`. Without either, or with `LORE_TEST_SKIP_FUSE` set, the smoke tests in `test_fuse.py` skip, and the Rust tests return at once and test nothing.

```bash
python3 scripts/lore-crate-flags/cargo.py test -p lore-fuse -p lore-revision -- needs_fuse::
```

The FUSE tests of `lore-integration-tests` also need its `integration_tests` feature and the services its tests use.

### Running the machine server's container tests

`test_uds_containers.py` runs a machine server with a container on each of its sockets, on Linux only. It skips unless `docker` reaches the daemon as you, and `LORE_UDS_CONTAINER_IMAGE` names an image present locally that can run binaries built on the host. It fails without the `uds-bench` example of `lore-server`, which it takes from `examples/uds-bench` beside the client binary, or from `LORE_UDS_BENCH_BINARY`. `LORE_UDS_CONTAINERS` sets how many containers reach the server through `LORE_UDS_SOCKET`: 8 by default, at least 2.

```bash
python3 scripts/lore-crate-flags/cargo.py build -p lore-client -p lore-server --bin lore --bin loreserver
python3 scripts/lore-crate-flags/cargo.py build -p lore-server --features uds-bench --example uds-bench
LORE_UDS_CONTAINER_IMAGE=ubuntu:26.04 uv run pytest scripts/test/test_uds_containers.py
```

### Running every test through one service

`LORE_TEST_SHARED_SERVICE=1` starts one service from the build under test and runs every command in it, except in tests that manage a service of their own through `lore_service_runner` or are marked `runs_in_process(reason)`:

```bash
LORE_TEST_SHARED_SERVICE=1 python3 dev.py smoke -- -n 4
```

A service that stops partway fails the tests that follow and isn't replaced. Each run has a socket and a global directory of its own, so several runs proceed side by side. The run stops the service when it ends, on Ctrl+C, SIGTERM or SIGHUP as well.

To use a service you started, name its socket in `LORE_TEST_SERVICE_SOCKET`. Start it as the harness starts its own, with a directory of its own for both paths:

```bash
python3 scripts/build-both.py
service_dir=$(mktemp -d)
LORE_SERVICE_SOCKET=lore_service-smoke LORE_GLOBAL_PATH=$service_dir \
    LORE_AUTH_PATH=$service_dir LORE_AUTH_STORE=fallback LORE_LOG_FILE=0 \
    target/debug/lore service run &
LORE_TEST_SERVICE_SOCKET=lore_service-smoke python3 dev.py smoke -- -n 4
```

### Running every test over virtual instances

`LORE_TEST_VFS` names the VFS for every repository a test creates or clones through the harness without naming one. The service mounts a virtual instance, so the run needs one:

```bash
LORE_TEST_SHARED_SERVICE=1 LORE_TEST_VFS=fuse python3 dev.py smoke -- -n 4
```

A test that clones bare, untracked or as a dry run keeps that form. A repository the run makes virtual gets a shared store of its own, `<path>.store`, unless the test asks for one. The harness detaches every Lore mount below a test's directories before it removes them.
