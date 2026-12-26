---
status: accepted
date: 2026-12-23
---

# ADR-00074: An async trait impl proves its futures `Send` under no where-clauses

## Context and Problem Statement

`#[async_trait]` turns each `async fn` of an impl into a method with the where-clauses
`'life0: 'async_trait, Self: 'async_trait`, and proves the body's future `Send` there, where it
coerces the future to `Pin<Box<dyn Future + Send>>`. The compiler keeps what it proves under a
function's where-clauses for that function alone, so each method proves its whole future again,
and with it the type of `self`, down to every type both hold. A self-profile of the cold build
found most of the trait solving of `lore-revision`, `lore-transport` and `lore-server` there:
about 78%, 95% and 95% of their `evaluate_obligation` time. A proof made in a function with no
where-clauses and no type parameters is shared with every other such function. How should Lore
implement a trait declared with `#[async_trait]`, and write a generic function that returns or
spawns a large future?

## Decision Drivers

- Each future is proved `Send` once, where the proof is shared.
- No heap allocation per item or per request beyond what `#[async_trait]` makes
  ([ADR-00040](00040-reduce-future-size-without-allocating.md)).
- The traits, and the many impls in tests, stay as they are.

## Considered Options

- Keep `#[async_trait]` on impls
- Declare the traits with `fn` returning `BoxFuture<'_, T>`
- Implement the traits with `#[lore_macro::async_trait_impl]`

## Decision Outcome

Chosen option: "Implement the traits with `#[lore_macro::async_trait_impl]`", because it moves the
proof to where it is shared without changing a trait, a test impl, or the allocations a call makes.

- A trait impl of an `#[async_trait]` trait for a type of its own crate, which has no generic
  parameters and isn't a test double, takes `#[lore_macro::async_trait_impl]` in place of `#[async_trait]`. Each `async fn` becomes an
  inherent `fn` with one lifetime and no where-clauses, which boxes the body as `#[async_trait]`
  writes it and where the `Send` proof is made, and the trait method in the form `#[async_trait]`
  gives it, which returns that box.
- A trait's default `async fn` whose future is large is written in the form `#[async_trait]`
  gives it and returns a box made in such a function, as `Protocol::revision` in
  `lore-transport` does.
- A function with type parameters, or with where-clauses, does not prove a large future `Send`
  itself: it spawns or boxes the future in a function of its own that has neither, and an
  `impl Future` it returns doesn't declare `+ Send`, so the caller proves it.
- `async-futures.md` §1 states the rule.

### Consequences

- Good, because the front end of `lore-server` and `lore-transport` loses most of its trait
  solving, and `lore-revision`, on the cold build's critical path, a part of it.
- Good, because a call allocates one box, as with `#[async_trait]`, and its future holds at most
  what it holds with `#[async_trait]`.
- Bad, because each method compiles to two functions rather than one, and a stack trace shows the
  inherent function's name.
- Bad, because the macro takes no generic parameters, elided lifetimes or where-clauses on the impl,
  and no `unsafe` method, generic parameters, `impl Trait` argument or return type, argument
  attribute, pattern other than an identifier or `_`, or borrowed return type beside a borrowed
  argument on a method, so such an impl stays with `#[async_trait]`, and a method names an associated type a supertrait
  declares, or one in a macro call's arguments, as `<Self as Trait>::Name`, not `Self::Name`.
- Bad, because a generic function that returns a future without `+ Send` says less in its
  signature: a caller that needs `Send` learns from the compiler that it holds.

## Pros and Cons of the Options

### Keep `#[async_trait]` on impls

- Good, because it needs no code of Lore's own.
- Bad, because every method proves its whole future again under its own where-clauses.

### Declare the traits with `fn` returning `BoxFuture<'_, T>`

- Good, because each impl method's signature has only late-bound lifetimes, with no macro.
- Bad, because every impl, more than a thousand methods in tests among them, is rewritten by hand,
  and the traits `tonic` generates for the gRPC services can't be declared so.

### Implement the traits with `#[lore_macro::async_trait_impl]`

- Good, because a change of one attribute per impl moves the proof, for Lore's traits and for
  `tonic`'s alike.
- Bad, because Lore keeps a macro that has to give the signature `#[async_trait]` gives.

## More Information

The rule is in [`async-futures.md`](../code-standards/async-futures.md) §1. The macro is
`lore_macro::async_trait_impl`.
