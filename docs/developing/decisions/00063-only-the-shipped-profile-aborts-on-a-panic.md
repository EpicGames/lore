---
status: accepted
date: 2026-12-14
amended: 2026-12-27
---

# ADR-00063: Only the shipped profile aborts on a panic

## Context and Problem Statement

The `release` profile set `panic = "abort"`, and `release-lto` inherited it. It was added so that a
panic in a developer's release build stops the process at once. Cargo always builds tests with
unwind, because the test harness must catch a failing test's panic and go on. So
`cargo test --release` built every library the binaries use twice, once per panic
strategy: 1005 build units instead of 702. The stress harnesses, which build in `release`, also
couldn't reuse the libraries the tests had built.

Which profiles abort on a panic?

## Decision Drivers

- The shipped build stops at the first panic, so that no task carries on over state a panic left
  half-written. The code standards rely on this ([tasks](../code-standards/tasks.md)).
- A test build after a small change compiles each library once.
- The stress harnesses still find every panic and name the run it happened in.

## Considered Options

- Abort only in `release-lto`; `release` and `iteration` unwind.
- Abort in `release`, as before.
- Abort in `release`, and add a separate profile that unwinds for release-mode tests.

## Decision Outcome

Chosen option: "abort only in `release-lto`", because it's the only option that builds each
library once for `cargo test --release` and leaves the shipped build as it was.

`panic = "abort"` is set in `[profile.release-lto]` only. Don't set it in `release` or in a profile
that `cargo test` uses: tests ignore it, and the libraries are then built twice. **Amended
2026-12-27:** `release` is the shipped build's profile and sets `panic = "abort"`, and
`release-lto` inherits `release` and sets nothing else. Development builds and tests use `dev`,
which unwinds, so they build each library once. Don't set `panic = "abort"` in `dev` or in a
profile that inherits it. **Amended 2026-12-27:** `release-lto` was removed, and `release` is the
shipped build.

### Consequences

- Good, because `cargo test --release` builds each library once, and the stress harnesses reuse the
  libraries the tests built. **Amended 2026-12-27:** this holds for `dev`, on which the tests and
  the stress harnesses build; `cargo test --release` builds the libraries the binaries use twice,
  once per panic strategy.
- Good, because the shipped build still aborts on a panic.
- Bad, because a panic in a `release` or `iteration` build no longer ends the process. A panic in a
  spawned task ends only that task, and the process goes on. The panic message still prints.
  **Amended 2026-12-27:** this holds for a `dev` build; a `release` build aborts.
- Bad, because the stress harnesses must report a panic as a failed run, since it no longer ends the
  process. `store_stress` reports a panic in a task spawned to outlive its operation as
  `spawned-panic`.
- Neutral, because a server image built from source with `lore-server/Dockerfile` builds with
  `release-lto`, as CI builds the binary of a production deployment, and so aborts. **Amended
  2026-12-27:** it builds with `--release`.

## More Information

The project measured the effect with `cargo test --release --workspace --no-run` and Cargo's unit
graph. Both stress harnesses gave the same results under abort and under unwind with the same
seeds, and found a panic injected in an operation, a library task, a worker and a spawned task.
