---
status: accepted
date: 2026-12-25
---

# ADR-00072: A crate awaits another crate's operation through a boxed or stacked form

## Context and Problem Statement

A crate compiles again every future it awaits, and every future that future awaits inline, down to
the first one erased behind a function that is neither generic nor inlined. `lore` and
`lore-server` awaited `lore-revision`'s high-level operations directly, so each of them compiled
those operations' futures a second time. In a release build after an edit to `lore-revision`, most
of `lore`'s machine code, and about a third of `lore-server`'s, was functions `lore-revision`'s own
library also holds. Erasing a future behind a box costs an allocation per call, which
[ADR-00040](00040-reduce-future-size-without-allocating.md) rules out on a path that runs per item
or per request, and erasing it in a buffer costs a copy of the future and a poll through a
pointer. The builds that developers and the tests run are rebuilt often, and gain from compiling
each future once; the shipped binaries' build, `release-lto`, is built rarely, and its binaries
would pay the erasure's allocations, copies and indirect polls on every call. How should a crate
await another crate's high-level operation?

## Decision Drivers

- Each future's code is compiled once, in the crate that defines it, in the builds that developers
  and the tests run.
- No heap allocation per item or per request ([ADR-00040](00040-reduce-future-size-without-allocating.md)).
- No allocation, copy or indirect call in the shipped binaries that awaiting the operation directly
  doesn't make.

## Considered Options

- Await the operation's future directly
- Await a boxed form for every operation
- Await a boxed form once per command, and a stacked form per request, in every build
- Await a boxed form once per command, and a stacked form per request, where debug assertions are
  on, and the operation's own future where they are off

## Decision Outcome

Chosen option: "Await a boxed form once per command, and a stacked form per request, where debug
assertions are on, and the operation's own future where they are off", because it compiles each
future once in the builds that developers and the tests run, without adding an allocation on a
per-request path, and leaves the shipped binaries as if each caller awaited the operation
directly.

- The crate that defines a high-level operation, one expected to take 10 ms or more, gives it a
  plain, non-generic form. Other crates await that form.
- The form is written once, as a function that returns the operation's future, with
  `#[lore_macro::boxed_in_debug]` or `#[lore_macro::stacked_in_debug]`, which generate its two
  versions. Where debug assertions are off, as in `release-lto`, the function is as written: it
  returns the operation's own future, and its callers compile that future as they would awaiting
  the operation itself. Where they are on, as in `dev` and `release` and the test builds of those
  profiles, it erases the future as below.
- Where the call runs once per client command or C API call, the form is `*_boxed_in_debug`, and
  where debug assertions are on it returns the future in a `Pin<Box<dyn Future>>`. Where the
  caller boxes the operation's future as a cold path (`async-futures.md` §1), the form is
  `*_boxed` and boxes it in every build, since the box is there for the size of the caller's
  future. The `*_boxed` forms `lore-revision` had before this decision, which `lore` awaits once per
  command, also box in every build until a later change gives them the switch.
- Where the call runs per request, connection or item, the form is `*_stacked_in_debug`, and where
  debug assertions are on it returns `StackFuture<'a, T, N>` from `lore_base::stack_future`. It
  stores the future in place in an `N`-byte buffer, with no heap allocation, and calls its poll
  and drop functions through pointers set where it is built. The buffer is an `UnsafeCell`, so a
  shared reference to the `StackFuture` leaves mutable the cells the future holds, which an
  operation it started may write while it is pending. `N` is `returned_size` of the function whose
  future it stores, computed at compile time, so the buffer fits that future exactly on every
  platform, profile and feature set. The form is `#[inline(never)]`, so that rustc doesn't inline
  it into a caller in another crate and compile the future there again. It is `extern "C"` where
  that removes a copy at its callers in a build that unwinds on a panic: a call that cannot unwind
  writes the future where the caller moves it next, not into a temporary.
- The switch is `cfg(debug_assertions)`, which `release-lto` alone of Lore's profiles turns off
  for Lore's crates. The panic strategy, which `release-lto` alone sets to abort, would serve as
  well for the binaries, but a test binary always unwinds, so a test run at `release-lto` would
  never compile the operations' own futures.
- `async-futures.md` §1 states the rule.

### Consequences

- Good, because in the builds with debug assertions `lore` and `lore-server` don't compile the
  futures of the operations they await through such a form, which shortens their front end and
  codegen.
- Good, because a per-request call allocates nothing more than before, and the thin client's
  revision diff loses the box it had at its call.
- Good, because a stacked buffer is its future's exact size, so in a build with debug assertions
  a future that awaits a `*_stacked_in_debug` form holds two pointers, and padding to a pointer's
  alignment, more than one that awaits the operation inline, and no size is kept by hand.
- Good, because the shipped binaries make none of the `*_boxed_in_debug` and
  `*_stacked_in_debug` forms' allocations, copies and indirect polls.
- Bad, because in the builds with debug assertions a command allocates once more for each
  `*_boxed_in_debug` form it awaits whose future its caller didn't box already, and a caller that
  awaits a `*_stacked_in_debug` form in its own state copies the future there once and polls it
  through a pointer the optimizer cannot inline.
- Bad, because `release-lto` compiles each operation's future in every crate that awaits it, as
  awaiting the operation directly does, so its front end and codegen gain nothing.
- Bad, because the two kinds of build run different code at each call: the tests, which build with
  debug assertions, run the erased forms, and the shipped binaries the plain ones. Both versions
  come from one function, which leaves the future's construction the same in both, but only a
  build without debug assertions compiles the plain ones: a caller that relies on the
  box being `Unpin` compiles with debug assertions and fails without them. A change to a form or
  its callers is checked at `release-lto` (`async-futures.md` §10), which no CI job does.
- Bad, because a panic while an `extern "C"` `*_stacked_in_debug` form builds its future aborts
  the process. Building it moves the arguments only, so nothing in it panics.

## Pros and Cons of the Options

### Await the operation's future directly

- Good, because it adds no allocation and no indirect call.
- Bad, because every crate that awaits the operation compiles its whole future tree again.

### Await a boxed form for every operation

- Good, because it compiles each future once, with no size to maintain.
- Bad, because it adds an allocation per request on the server's paths.

### Await a boxed form once per command, and a stacked form per request, in every build

- Good, because it compiles each future once and adds no allocation per request.
- Bad, because each command allocates once more for each boxed form in the shipped binaries, and
  each stacked form adds one copy of the future where its caller awaits it in its own state.

### Await a boxed form once per command, and a stacked form per request, where debug assertions are on, and the operation's own future where they are off

- Good, because it compiles each future once in the builds with debug assertions, and the shipped
  binaries pay none of the erasure's costs.
- Bad, because the shipped build compiles the futures again in their callers, and runs code the
  tests don't.

## More Information

The rules on allocation are in [`async-futures.md`](../code-standards/async-futures.md) §1, and the
mechanism in [`testing.md`](../code-standards/testing.md), *Awaiting `lore`'s dispatch and the
service's run*. `StackFuture` is Lore's own type rather than the `stackfuture` crate's: that crate's
constructor isn't inlined and copies the future twice, and its buffer size is chosen by hand. The
`debug-assertions` setting of `[profile.release-lto]` in the workspace's `Cargo.toml` selects the
plain versions; tokio's spawn depends on debug assertions too (`[profile.release.package.tokio]`).
