---
status: accepted
date: 2026-12-19
amended: 2026-12-27
---

# ADR-00066: Only the shipped profile optimizes at link time

## Context and Problem Statement

Tests and local builds use the `release` profile, as [running tests](../code-standards/running-tests.md#build-profile)
describes. It left `lto` unset, so rustc applied its default to every crate the profile optimizes
in more than one code generation unit: thin link-time optimization across the units of that crate.
`release` compiles incrementally, so a crate has up to 256 units. With that optimization, a crate
an edit reached generated about half of its units again or more: an edit of one function body in
`lore-revision` had `lore-revision` generate 159 and 236 of its 256 units again in two runs, and
`lore-server` 254 of its 256, and the `lore` crate generated 121 to 245 of its 256 after the edits
that reached it. That dominated a rebuild after an edit of a library crate. The `iteration` profile
was `release` with `lto = "off"`, but nothing built or tested with it.

Which profiles optimize at link time?

## Decision Drivers

- A rebuild of the tests and the binaries after an edit is quick.
- The shipped build, `release-lto`, keeps its fat link-time optimization and every other setting.
  **Amended 2026-12-27:** `release-lto` was removed, and `release` is the shipped build.
- One profile serves tests and local builds, with the commands the docs, scripts and CI already
  use.

## Considered Options

- `lto = "off"` in `release`, and remove `iteration`.
- Keep `release` as it was, and keep `iteration` for fast rebuilds.
- Build and test with `iteration`.

## Decision Outcome

Chosen option: "`lto = "off"` in `release`, and remove `iteration`", because it's the only option
that makes the builds every doc, script and CI job runs rebuild quickly, and it leaves
`release-lto` as it was: that profile sets `lto = "fat"` itself. **Amended 2026-12-27:**
`release-lto` was removed, and `release` is the shipped build.

Link-time optimization belongs to `release-lto` alone. Keep `lto = "off"` in `release` and in any
profile tests use. **Amended 2026-12-27:** the shipped build's profile is `release`, which sets
`lto = "fat"`, and `release-lto` inherits it and sets nothing else. Development builds and tests
use `dev`, which keeps `lto = "off"`, as any profile tests use does. **Amended 2026-12-27:**
`release-lto` was removed, and `release` is the shipped build.

### Consequences

- Good, because a rebuild after an edit, and a cold build, take less time, less CPU time and less
  memory.
- Good, because `release-lto` builds with the same compiler command lines, and the same binaries,
  as before. **Amended 2026-12-27:** `release-lto` was removed, and `release` is the shipped build.
- Bad, because code built with `release` runs slower: 6% to 10% on average in the State's node
  operation bench, and up to 1.34 times as long in some of its workloads. Tests run code further
  from the shipped build's, which already differs in its debug assertions and panic strategy.
  **Amended 2026-12-27:** this holds for `dev`, which has the settings `release` had here.
- Bad, because a wall-clock benchmark built with `release` measures code further from the shipped
  build's, and doesn't compare with numbers recorded before this decision. A benchmark that stands
  for the shipped build builds with `release-lto`. **Amended 2026-12-27:** a benchmark built with
  `release` measures the shipped build's code.
- Neutral, because no server image changes: `lore-server/Dockerfile` builds from source with
  `release-lto`, and the published images package the binaries built with `release-lto`.
  **Amended 2026-12-27:** `lore-server/Dockerfile` builds with `--release`, the same build.
- Neutral, because the instruction gate builds its benches with `release` in one code generation
  unit, where rustc applies no link-time optimization by default either. Its builds change only in
  cargo's unit hashes, which hash the profile's `lto`: built that way, 21,922 of the 21,981
  functions of `state_bench` keep their name and size. **Amended 2026-12-27:** the gate builds on
  `dev`, with the same settings as its `release` builds had.

## More Information

The project measured the decision on x86_64 Linux, on a machine with 44 processors and 64 GiB, with
rustc 1.99.1, in two alternating runs per profile of `cargo build --release -p lore-client -p
lore-server --bin lore --bin loreserver`. The table gives the means of wall and CPU time:

| Build | Before | After |
| --- | --- | --- |
| From an empty target directory | 270 s, 2,741 s CPU | 228 s, 1,709 s CPU |
| After an edit of one function body in the `lore` library crate | 108 s, 428 s CPU | 74 s, 112 s CPU |
| After an edit of one function body in `lore-revision` | 135 s, 1,574 s CPU | 97 s, 724 s CPU |
| After an edit of another function body in `lore`, one run | 80 s, 439 s CPU | 10 s, 19 s CPU |

With `lto = "off"`, the `lore-revision` edit had `lore-revision` generate 35 and 41 of its units
again, and `lore-server` 45, and the two `lore` edits had `lore` generate 75 and 27. Most of what
remains of a rebuild after the first `lore` edit is the code generation of that crate, where a few
large units run alone. A `release-lto` build gave the same compiler command
lines and byte-identical binaries before and after. In `release`, the only difference was
`-C lto=off` on the optimized units.

The State's node operation bench, `lore-revision/examples/state_bench`, ran twice per profile. The
geometric mean of its throughputs fell by 6% and 7%, and its single-thread throughputs by 9% and
10%. Of its 135 workload results, 34 were more than 10% slower in both runs, up to 1.34 times as
slow on the mean of the two, and 8 were more than 5% faster in both.
