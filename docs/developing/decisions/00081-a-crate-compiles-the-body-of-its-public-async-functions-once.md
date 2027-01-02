---
status: accepted
date: 2027-01-01
---

# ADR-00081: A crate compiles the body of its public async functions once

## Context and Problem Statement

An optimized rustc build compiled the body of an async function again in every crate that awaited
it, and in every crate that awaited a function that awaited it, down to the first body erased
behind a box or a buffer. In a `dev` build, the other Lore crates held about 460 KB of the async
bodies of `lore-transport`, in up to 24 copies each: its sessions, its connection, its token
exchange and its QUIC and gRPC clients. Each copy cost processor time in every build of those
crates, and most of them are rebuilt after any edit below them. How should a crate have the body
of a public async function compiled only where it is defined?

## Decision Drivers

- Each body is compiled in its own crate alone, in the builds with debug assertions that
  developers and the tests run.
- No heap allocation per item or per request
  ([ADR-00040](00040-reduce-future-size-without-allocating.md)).
- No copy of a future or of its arguments, and no argument stored twice in a future, that
  awaiting the function directly doesn't make.
- The shipped build, `release`, compiles each body in its callers, as when they await the
  function directly, and pays no call on a per-item path that it didn't pay.

## Considered Options

- Await the function directly
- Box its future
- Store its future in a `StackFuture`
- Mark its body `#[inline(never)]` where debug assertions are on

## Decision Outcome

Chosen option: "Mark its body `#[inline(never)]` where debug assertions are on", because it is
the only option that compiles the body once without an allocation or an indirect poll.

- A public async function that other crates await, and that is too large for LLVM to inline at an
  ordinary call, is a non-generic `pub async fn` marked
  `#[cfg_attr(debug_assertions, inline(never))]`. rustc then compiles its body only in its own
  crate: a caller names it as an undefined symbol, and holds its future inline as before.
- The attribute has no such effect on a method, on a generic function or one with an
  `impl Trait` argument, or on a `fn` that returns an `async move` block. Such a function keeps
  its signature and returns, without awaiting it, the future of a marked `pub async fn`, nested in
  it or in a private module, that takes the receiver as `this`. A generic function may keep a thin
  generic part around a non-generic marked body.
- A function on a per-item path that takes an argument larger than a pointer by value, and uses it
  after an await, returns an `async move` block that owns its arguments and lends them to the marked
  body, which takes out what it consumes: an `async fn` would store each such argument twice. The
  body takes each argument by reference. Where the arguments are many and no other code calls the
  body, the block holds them as one struct and lends one reference to it, so the body's future holds
  one pointer for them all. With debug assertions the marked body's constructor isn't inlined
  either, so a block that awaits its future builds it in a temporary and copies it in. The block
  awaits it all the same, and doesn't pin it in place as
  [ADR-00073](00073-pin-a-large-per-item-future-in-place-where-pin-copies-it.md) describes: for
  `StorageSession::put` and `copy`, such a pin removed about 2 copies and 0.5 KB per call in `dev`
  and none in `release`, which doesn't justify `unsafe` code. Where the block would make the future
  larger than the `async fn` it replaces, and on a path that runs once per command, the function
  passes such an argument to the body by value, which stores it twice as that `async fn` did.
- A function small enough to be inlined, one that only forwards to another future, and a generic
  function whose body can't be separated from its type parameters stay as they are.
- The attribute is off where debug assertions are off. A call of a marked body that isn't inlined
  cost about 0.2 ns in `dev` and about 7 ns in a build with fat link-time optimization, measured
  with rustc 1.101. The shipped build would pay that on every call and gain nothing from it, as
  it is built rarely.
- `async-futures.md` §1 states the rule.

[ADR-00072](00072-a-crate-awaits-another-crates-operation-through-a-boxed-or-stacked-form.md)
stays as it is for the high-level operations of `lore-revision` that `lore` and `lore-server`
await: they keep their boxed and stacked forms, which erase the future as well as its body, until
a later change measures them against a marked body. A marked body meets that ADR's aim, a form
whose code is compiled once, in its crate, with debug assertions, without the copy and the
indirect poll of a stacked form. It is the form for every other public async function that other
crates await, the connects and token exchanges of `lore-transport` among them, which no boxed or
stacked form covered.

### Consequences

- Good, because the other Lore crates compile almost none of `lore-transport`'s async bodies. In
  a plain `dev` build, the bodies defined in them fell from 459 KB to 12 KB, and their machine
  code, with the generic functions those bodies instantiated, fell by 2.1 MB:
  `lore-notification`'s from 888 KB to 131 KB.
- Good, because no allocation, lock or atomic operation is added, and a per-item function with an
  owning block holds its arguments once, so its future is smaller than that of the `async fn` it
  replaces, in every build.
- Good, because the shipped build compiles each body in its callers, as before.
- Neutral, because `quic::client::reconnect`, which runs once per reconnect, has an owning block to
  keep its generic part thin, not to be smaller: its future grows by 32 bytes, and it calls its
  adapter's two methods through `&dyn Fn` in every build, once per reconnect attempt.
- Bad, because a call in a build with debug assertions makes a call of the body that the
  optimizer can't inline, and the caller's code can't be specialized to its arguments.
- Bad, because a method or block that forwards to a marked body is written twice, and a reader
  follows one more call to the code.
- Bad, because in a build with debug assertions a marked body's constructor isn't inlined either,
  so a caller that awaits its future directly may build it in a temporary and copy it into its
  own state. An owning block does so too.
- Bad, because a future's drop glue is still compiled in every crate that drops it.
- Bad, because the builds with and without debug assertions differ in what is inlined, so a
  measurement of one is not a measurement of the other.

## Pros and Cons of the Options

### Await the function directly

- Good, because it adds no call, allocation or copy.
- Bad, because every crate that awaits the function compiles its body and the bodies it awaits.

### Box its future

- Good, because the future and its body are compiled once, and the caller's future is smaller.
- Bad, because it allocates per call, which ADR-00040 rules out on a per-item or per-request path.

### Store its future in a `StackFuture`

- Good, because it compiles the future once without an allocation.
- Bad, because the caller copies the future into its own state, polls it through a pointer, and
  the form is written and checked in two versions.

### Mark its body `#[inline(never)]` where debug assertions are on

- Good, because the future stays inline in its caller, and nothing is allocated.
- Bad, because it works on a non-generic `pub async fn` alone, so methods and blocks need a
  forwarding body.

## More Information

The attribute's effect on methods is rust-lang/rust#168408; revisit the forwarding bodies once a
method's own attribute has the same effect. The measurements are in the change that made the
decision, for `lore-transport`.
