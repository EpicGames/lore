---
status: accepted
date: 2026-12-24
---

# ADR-00076: An impl of a crate's own trait implements no method returning `impl Trait`

## Context and Problem Statement

rustc 1.100 wf-checks each method of a trait impl, and where the trait is the crate's own and
declares the method `async fn` or with `impl Trait` in its return type, it asks for the crate's
effective visibilities before it knows whether it has anything to report. Computing them
borrow-checks every async fn and every function returning `impl Trait` of the crate, on one
thread, before the parallel borrow check starts. One such impl method anywhere in a crate is
enough. `lore-revision` had 137 of them and `lore` 191, most of `lore`'s written by
`#[derive(LoreArgs)]`, and that serial stretch was a large part of their front end, which bounds
Lore's cold build. How should a crate write a trait that impls in the same crate implement with
async methods, without the serial stretch, an allocation per item or a larger future?

## Decision Drivers

- Lore's cold build and its rebuilds after an edit are shorter on the current stable compiler.
- No heap allocation per item or per request ([ADR-00040](00040-reduce-future-size-without-allocating.md)),
  and no future on such a path grows.
- No copy of a future, and no indirect call, on a hot path.
- A later change cannot bring the serial stretch back unnoticed.

## Considered Options

- Keep `async fn` and `-> impl Trait` methods in impls of the crate's own traits
- Box every such method's future (`#[async_trait]`, or a `BoxFuture` return)
- Replace the trait with a closed enum that dispatches to each impl
- Provided methods that branch on an associated constant of the impl
- Associated future types, each impl's future stored in a `StackFuture`
- Inherent methods where no code is generic over the trait, and elsewhere associated future types
  named by the impl, or through the impl's functions passed as values

## Decision Outcome

Chosen option: "Inherent methods where no code is generic over the trait, and elsewhere
associated future types named by the impl, or through the impl's functions passed as values",
because it removes the serial stretch, and no future on a per-item or per-request path grows or
gains an allocation, a copy or an indirect call.

- In `lore-revision` and `lore`, no impl of a trait the crate defines implements a method that the
  trait declares `async fn` or with `impl` in its return type. A provided method that no impl
  overrides is allowed, and so is an impl of another crate's trait.
- Where only a dispatching enum calls the impls, as with the providers' operations, the methods
  are inherent, and the enum carries their documentation.
- Where code is generic over the trait, the trait names each future as an associated type. An impl
  whose future has a name gives it: a ready future that holds nothing, or a library type such as
  tokio's `TaskLocalFuture`. An impl whose future is an `async fn`'s, which has no name, passes
  the function as a value, and the generic code is generic over the function's type. A helper
  trait with an associated future type, and a blanket impl over `Fn` types, names that future, as
  `find::ReadWalkMetadata` and `state::node::MarkBelow` do. Its `Send` bound lets the generic code
  declare its own future `Send`. An `AsyncFn*` bound with reference arguments in its place fails to
  prove `Send` on rustc 1.100 where the generic future is spawned and the function's future borrows
  those arguments; one whose callers name a concrete function, as `branch::record`'s do, proves
  it.
- A method whose every caller boxes its future, on a cold path, returns a `BoxFuture` in place of
  that box, as `hold::LocalContent::holds_content` does: the same allocation, behind a pointer
  one word wider, polled through a vtable.
- Code that only `test-util` builds compile is exempt: it reaches only
  test builds.
- `scripts/check-local-trait-futures.py`, a pre-commit hook that CI's lint job runs, fails a change
  that adds such a method to `lore-revision` or `lore`, in any `cfg` branch.
- `async-futures.md` §1 states the rule.

### Consequences

- Good, because `lore-revision` and `lore` borrow-check their bodies on the front end's threads
  from the start, which shortens their front end and Lore's cold build.
- Good, because a generic function still compiles once per impl and holds that impl's future
  alone, as it did with the trait's own `impl Trait` methods.
- Good, because the check reads source tokens, so it costs seconds, needs no build, and covers the
  `cfg(windows)` and `cfg(target_os = "macos")` code a Linux build never compiles.
- Bad, because a generic function takes the impl's functions as arguments, and a helper trait with
  a blanket impl stands where an `async fn` in the trait would, which is more code to read.
- Bad, because two traits whose impls' futures differ little became enums, at a cost off the
  per-item paths: `file::dirty::FileCheck`, whose three walks share the largest's states, 8 bytes
  more in the once-per-command futures of `dirty`, `stage`, `commit`, `sync`, `merge` and
  `branch switch`; and `fs::prefetch::ReadContext`, an `Either` in each warm-up's future.
  `fs::hold::HoldHost` is an enum too, at no cost: FUSE is its only provider, so it holds one
  reference.
- Bad, because a test build, which turns on `test-util`, keeps the serial stretch while the
  lock-store suite's adapters implement `lock::causal::transaction::Reserve` in `lore-revision`.
  The production impl, in `lore-server`, cannot name its futures without a rewrite of its store.
- Bad, because the check reads tokens, not a build: it tells same-named traits apart only by a
  path from `crate`, `self` or `super` that no `use`, macro or `include!` can rebind, and reads any
  other path by its last name, whatever `use` items bring into scope. Only a path that starts with
  `::`, or with a dependency's name that nothing in the crate also binds, is another crate's. So a
  trait of another crate imported by name or under a glob, or a trait of another module imported
  by name, is taken for the crate's own where they share a name, and an impl whose trait a macro
  variable names is reported. These fail safe.

## Pros and Cons of the Options

### Keep `async fn` and `-> impl Trait` methods in impls of the crate's own traits

- Good, because it is the plainest form.
- Bad, because one such method serializes the borrow check of the whole crate.

### Box every such method's future

- Good, because the future is named, and the trait can be used as `dyn`.
- Bad, because it allocates per call, on per-item and per-request paths
  ([ADR-00040](00040-reduce-future-size-without-allocating.md)).

### Replace the trait with a closed enum that dispatches to each impl

- Good, because it is simple, and the generic code compiles once.
- Bad, because every caller holds the largest variant's future: a FUSE warm-up's resolve future of
  each recorded path, allocated per path, grew from 184 to 1,776 bytes, the size of SWFS's.

### Provided methods that branch on an associated constant of the impl

- Good, because the impls keep their own types and implement no method.
- Bad, because rustc lays out a future from its generic body, so an impl that never takes a branch
  still reserves that branch's future: the revision-history lookups grew by 456 bytes, the
  server's per-request handlers among them.

### Associated future types, each impl's future stored in a `StackFuture`

- Good, because each future is named at its exact size.
- Bad, because it copies the future once per call and polls it through a pointer, per item on the
  paths that used it.

### Inherent methods, associated future types named by the impl, or functions passed as values

- Good, because no future grows, and nothing is boxed or copied.
- Bad, because a generic function takes its impl's functions as values, through a helper trait.

## More Information

The rule is in [`async-futures.md`](../code-standards/async-futures.md) §1. The decision applies to
`lore-revision` and `lore`, whose front end bounds the cold build. Measured on rustc 1.100.1 with
CI's build options, against the code before it: the rebuild of Lore's crates after an edit of its
macro crates took 121.6 s against 136.1 s (median of 5 each), and `lore-revision`'s front end
38.1 s against 51.3 s, with no change in the compiler's peak memory. The check's tests are in
`scripts/test/test_check_local_trait_futures.py`. Revisit the decision when the stable compiler
computes effective visibilities only where it has a lint to report (rust-lang/rust#167999).
