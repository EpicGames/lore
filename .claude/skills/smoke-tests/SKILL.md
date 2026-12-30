---
name: smoke-tests
description: Build the project with Cargo and run smoke tests with pytest. If build or tests fail, proposes a plan to fix the issues.
argument-hint: [workers=N] [test filter]
---

# Smoke Tests

Run the project's smoke test suite, handling any build or test failures.

## Arguments

The skill accepts optional arguments: a worker count for parallel execution and/or a test filter (e.g., `/smoke-tests`, `/smoke-tests workers=9`, `/smoke-tests workers=9 test_replication`).

Ports for `loreserver` are allocated dynamically by the test harness (free ephemeral ports asked from the OS), so concurrent invocations of this skill don't collide and there's no per-session port bookkeeping to do.

### Workers (optional, `workers=N`)

An argument matching `workers=N` enables pytest-xdist parallel execution with N workers by adding `-n N` to the pytest command. If omitted, no `-n` flag is added and tests run sequentially.

All workers in a run share a single `loreserver` launched by `gw0`; secondary worker fixtures used in `test_replicated_store` and `test_topology` allocate their own free ephemeral ports dynamically. Pick whatever worker count fits the host — there's no per-session cap.

The skill runs the smoke suite of the one-build workflow, `python3 dev.py smoke`, which runs `python3 scripts/build-both.py --smoke --` with the options after it, as `docs/developing/code-standards/running-tests.md` describes in *One build for both suites*: it builds the binaries and `liblore` with the unit tests' features into `debug` in the target directory, on the `dev` profile, checks that they were built with `test-util`, and runs the suite with the check that ends its session where one of them wasn't, for a filtered run and a full run alike.

### Test Filter (optional)

Any argument that isn't `workers=N` is treated as a test filter and passed to pytest via `-k`. This uses pytest's keyword expression matching, which supports:

- **Module name**: `test_replication` — runs all tests in files/classes matching that name
- **Test function name**: `test_basic_put` — runs tests matching that name
- **Compound expressions**: `test_replication and test_basic` — combines filters with `and`, `or`, `not`

A filter that matches only tests marked `slow` selects none, and pytest exits with 5. Add `-m slow`.

Examples:
- `/smoke-tests` — the smoke tests, sequential, **dev build** (no filter)
- `/smoke-tests workers=9` — the smoke tests, 9 parallel workers, **dev build** (no filter)
- `/smoke-tests test_replication` — replication tests, sequential, **dev build**
- `/smoke-tests workers=4 test_replication` — replication tests, 4 workers, **dev build**
- `/smoke-tests test_basic_put` — `test_basic_put`, **dev build**
- `/smoke-tests workers=9 "test_replication and not test_slow"` — compound filter, 9 workers, **dev build**

## Instructions

### Step 1: Parse Arguments

Split the provided arguments on whitespace:

1. **Arguments matching `workers=N`** set the xdist worker count. If none is given, no `-n` flag is added (sequential execution).
2. **All other arguments** are treated as a pytest `-k` test filter. If none is given, no `-k` flag is added (the smoke tests run).

### Step 2: Build and Run

Run the build and the smoke tests in one command. Append `-n ${WORKERS}` if workers was specified, and `-k "${TEST_FILTER}"` if a test filter was provided. Do not pass `--lore-remote-*-port` or `--lore-remote-url` (the harness allocates ports dynamically), nor `--lore-client-binary` or `--lore-server-binary`: the script runs the suite on the binaries its build wrote, and the suite's check fails a run on binaries built without `test-util`.

**Base command (sequential):**
```bash
python3 dev.py smoke -- --log-cli-level=INFO
```

It runs `python3 scripts/build-both.py --smoke -- --log-cli-level=INFO`, which selects the tests marked `smoke` and not `slow`.

**With workers (parallel execution):** append `-n ${WORKERS}`

**With test filter:** append `-k "${TEST_FILTER}"`

Example: 4 workers, filter `test_replication`:
```bash
python3 dev.py smoke -- --log-cli-level=INFO \
  -n 4 \
  -k "test_replication"
```

`scripts/build-both.py` runs the unit tests' build first, which after an edit also compiles the unit tests of the crates the edit reaches, then the binaries' build, then the suite. Its output names each build as it starts, and it exits with the status of the first step that failed.

### Step 3: Handle Failures

If a build or the tests fail:

1. Analyze the compiler errors or the test output to understand the root cause
2. Use EnterPlanMode to propose a fix plan
3. After user approval, implement the fixes
4. Run the command again to verify the fix
5. Continue until all tests pass

## Notes

- The smoke tests run the `lore` and `loreserver` binaries and `liblore` that the script's build wrote to `debug` in the target directory, `./target/debug/` unless `CARGO_TARGET_DIR` names another
- To run the full unit suite as well, use `python3 dev.py test` (`python3 scripts/build-both.py --unit --smoke`), which runs the build both suites share and then both suites, as `running-tests.md` describes in *One build for both suites*
- Tests marked `swfs` need the EpicVFS driver (Windows only). If the machine lacks the driver, add `-m "smoke and not slow and not swfs"`.
- Read relevant code standards from `docs/developing/code-standards/` when fixing issues
- **Use a 40-minute timeout** for the command, which builds and runs the tests
- **Do not use `head` or `tail`** to view build or test output. Instead, redirect output to a timestamped temp file (e.g., `python3 dev.py smoke 2>&1 | tee /tmp/smoke-20260303-1425.log`) and use the Read tool to inspect the results. The timestamp disambiguates concurrent runs.
