---
status: accepted
date: 2026-12-21
---

# ADR-00071: A test awaits its body in its own task

## Context and Problem Statement

`lore-revision`'s unit tests ran most test bodies the way an entry point runs a request
(see [Task spawning](../code-standards/tasks.md#server-crate-lore-server)). For those bodies,
the tests set the execution context with `LORE_CONTEXT.scope`, spawned the scoped body and
awaited the task's handle. Shared helpers such as `run` and `in_execution` did the same and
required a `Send + 'static` bound on the body to spawn it. A spawn requires the body's future to
be `Send`. At every spawn, the stable compiler proves this for the whole future, including every
future it awaits inline. Merging, switching branches and committing involve large futures.
Those proofs took most of the time the compiler spent checking the crate's unit test binaries.
Checking function bodies took 128 s of the 136 s for `unit_revision_merge` and 85 s of the 90 s for
`unit_dirty`. A test needs the execution context, not a task of its own. How should a test run
its body?

## Decision Drivers

- How long it takes to check the test binaries in a local `cargo check` or clippy run, in the
  pre-commit hook, in the CI lint job, and in an editor's language server.
- A test runs the code under test in the execution context that code has in production.
- A test's future stays below clippy's `large_futures` limit. The lint job enforces that limit.
- What each test checks stays the same.

## Considered Options

- Spawn the scoped body and await the task's handle.
- Await the scoped body in the test's own task, unboxed.
- Await the scoped body in the test's own task, boxed, through a helper.

## Decision Outcome

Chosen option: "Await the scoped body in the test's own task, boxed, through a helper", because it
removes the `Send` proofs and keeps every future under the `large_futures` limit. It costs the same
one allocation per body that the spawn already made.

- A `lore-revision` unit test or a helper that runs a test's body passes the scoped body to
  `in_place` in `tests/support/helper.rs`. `in_place` boxes the body. The test or helper awaits
  the box in the test's own task. A helper that runs a body doesn't require `Send` or `'static`
  for it.
- A test spawns its body and immediately awaits the handle only when it tests the spawn itself.
  Examples include a spawned task inheriting the caller's execution context or its cancellation.
  Tasks that a body spawns to run beside it are spawned as before.
- `testing.md` §3 states the rule.

### Consequences

- Good, because checking the eight unit test binaries takes 23 s instead of 143 s. The check for
  `unit_revision_merge` takes 5 s instead of 136 s. The check for `unit_dirty` takes 9 s instead
  of 90 s. We measured all times on a 32-processor Linux machine with 32 build jobs.
- Good, because with third-party crates already built, rebuilding the workspace's crates and
  their tests takes 388 s instead of 473 s. The binaries' compiler front ends no longer determine
  the longest build path. Clippy over every target of the workspace's crates, run as the lint job
  runs it, takes 185 s instead of 261 s.
- Good, because a test body still runs on the same runtime and in the same execution context.
  `runtime()` supplied the test's own runtime for the spawn, and the caller awaited the handle
  at once. Each body still needs one allocation, now in its box instead of its task.
- Bad, because on a multi-thread test runtime, the body runs on the thread that blocks on the test,
  not on a runtime worker. Tasks the body spawns still run on the workers.
- Bad, because nothing enforces the rule. A test that spawns its body with a `Send` bound compiles
  and passes. It only slows the check.

## Pros and Cons of the Options

### Spawn the scoped body and await the task's handle

- Good, because production code uses this pattern at its entry points.
- Bad, because the required `Send` proofs determine how long it takes to check the test binaries.

### Await the scoped body in the test's own task, unboxed

- Good, because it avoids the `Send` proofs without an allocation.
- Bad, because each future that awaits a body stores it inline. Futures of 7 to 15 KB then exceed
  `lore-revision`'s `large_futures` limit of 7,000 bytes. The lint job rejects about 650 of them.

### Await the scoped body in the test's own task, boxed, through a helper

- Good, because it avoids the `Send` proofs and keeps futures that await a body small.
- Neutral, because the helper allocates the body once, as spawning does.
- Bad, because a test that spawns its body still compiles, so enforcing the rule depends on review.
