---
status: accepted
date: 2026-12-24
amended: 2026-12-27
---

# ADR-00075: A crate scopes a task-local through one future type per task-local and output

## Context and Problem Statement

A crate compiles a future of its own again for each task-local scope it runs in: tokio's
`LocalKey::scope` returns a `TaskLocalFuture` of the scoped future's type, with its own copy of the
scope machinery, and the compiler places every copy in one codegen unit of the crate. In `lore`
and `lore-server`, that unit took the longest to generate code for. How should a crate run a
future with a task-local value set?

## Decision Drivers

- No single codegen unit bounds a crate's code generation.
- The scoped future sees the value at every poll and when it is dropped, as with tokio's form.
- No allocation, and no runtime cost a user can measure.

## Considered Options

- Scope a task-local with tokio's `LocalKey::scope`
- Scope a task-local through `lore_base::task_local::scope`
- Scope a task-local through a future of Lore's own over `LocalKey::sync_scope`

## Decision Outcome

Chosen option: "Scope a task-local through `lore_base::task_local::scope`", because it compiles
the scope machinery once per task-local and output without a clone per poll.

- Library code scopes a task-local through `lore_base::task_local::scope`, not tokio's
  `LocalKey::scope`. `lore_base::task_local::scope` polls and drops the future through a `dyn`
  call in a `TaskLocalFuture` whose type depends only on the task-local's type and the output.
- The scope of a spawned task, in `lore_base::runtime::spawned_task`, keeps tokio's form: each of
  its scopes is compiled in the crate that spawns the task, and there the adapters cost more code
  than they save.
- Test code keeps tokio's form, and so do the State's scheduling hooks, which name tokio's
  `TaskLocalFuture` type.
- `tasks.md`, *Task-local scopes*, states the rule.

### Consequences

- Good, because a crate compiles the scope machinery once for each task-local and output, and the
  codegen unit that held every copy no longer bounds `lore`'s and `lore-server`'s code generation.
- Bad, because each poll of a scoped future makes a call that is not inlined and an indirect call
  more than tokio's form, builds a `TaskLocalFuture` on the stack, and moves the value into it and
  back.
- Bad, because a scoped future dropped after a poll that unwound is dropped without the value,
  which tokio's form keeps. A build that aborts on a panic, such as `release-lto`, never gets there.
  **Amended 2026-12-27:** such as `release`, the shipped build, which `release-lto` inherits.
  **Amended 2026-12-27:** `release-lto` was removed, and `release` is the shipped build.

## Pros and Cons of the Options

### Scope a task-local with tokio's `LocalKey::scope`

- Good, because it needs no code of Lore's own.
- Bad, because each crate compiles tokio's scope machinery once for each future it scopes, and
  every copy lands in the same codegen unit, which then bounds the crate's code generation.

### Scope a task-local through `lore_base::task_local::scope`

- Good, because the scope machinery is compiled once for each task-local and output, and the
  per-future part is a poll and a drop through `dyn`.
- Bad, because each poll makes two more calls and builds a `TaskLocalFuture` on the stack.

### Scope a task-local through a future of Lore's own over `LocalKey::sync_scope`

- Bad, because `sync_scope` takes the value by value and drops it, so each poll would clone the
  value, an atomic increment and decrement of the execution context's shared count.

## More Information

The rule is in [`tasks.md`](../code-standards/tasks.md), *Task-local scopes*, and the type in
`lore-base/src/task_local.rs`.
