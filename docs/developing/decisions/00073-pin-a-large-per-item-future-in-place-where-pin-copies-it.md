---
status: accepted
date: 2026-12-23
amended: 2026-12-27
---

# ADR-00073: Pin a large per-item future in place where `pin!` copies it

## Context and Problem Statement

Commit wrote each file to the immutable store through the storage crate's write future, 2,232 bytes.
It awaited the future through a `Map` combinator, and the future was copied for every file: whole
three times in `release`, and in `release-lto` whole once at the await and 160 bytes of it once when
the `Map` was built. `std::pin::pin!` took the future as a value, which the compiler built in a
stack temporary and copied into the awaiting future's state. Binding the call with `let` and pinning
the binding with `Pin::new_unchecked` built it in its final place, but took an `unsafe` block that
every later use must keep sound. When may a future be pinned in place this way, and what must each
use keep? **Amended 2026-12-27:** in this record, `release` names the development build that
profile was when the copies were counted, whose settings `dev` has, and `release-lto` the shipped
build, which `release` is.

## Decision Drivers

- No copy of a large future per item (per fragment, file, node, request or connection) on a hot
  path, as [ADR-00040](00040-reduce-future-size-without-allocating.md) allows no allocation per
  item.
- `unsafe` code only where a measurement shows what it buys, with a safety argument that a
  reviewer can check at the site.
- No allocation added to remove the copy.

## Considered Options

- Await the call
- Pin the call with `pin!` or `tokio::pin!`
- Box the call
- Pin the `let` binding in place with `Pin::new_unchecked`

## Decision Outcome

Chosen option: "Pin the `let` binding in place with `Pin::new_unchecked`", because it is the only
option measured to remove the copy without an allocation.

A future may be pinned in place only when all of these hold:

- It is large, and a per-item path awaits it.
- The callee returns the future itself. A combinator such as `map` around it copies it once more,
  in whole or in part, when the combinator is built, so its result is mapped after the await.
- Counting the copies of a command that runs the site, against the base, shows the copy that
  `pin!` makes there and shows that pinning in place removes it. A size test can't see the copy.
  [More Information](#more-information) describes the count.

Otherwise the future is awaited or pinned with `pin!`.

Every use keeps this safety argument, and states it in a `// SAFETY:` comment at the site:

1. The `let` binds the call's result to a local of the async body that awaits it. The local isn't
   a field, a static, a closure capture or a value that the code returns.
2. The next statement, in the same block, shadows the binding with
   `unsafe { Pin::new_unchecked(&mut future) }`. No code reads, borrows or polls the future between
   the two statements.
3. After the shadow, no code can name the owned binding, so nothing moves, swaps or replaces the
   future.
4. The enclosing future is polled only through `Pin`, so its state, which holds the local from the
   `let` on, keeps one address until it is dropped. The local stays at that address until its scope
   ends and is dropped there. If the enclosing future is dropped part way, the local is dropped in
   place with it.
5. The future isn't wrapped in `ManuallyDrop` or passed to `mem::forget`.

`pin!` relies on the same conditions, but it moves the value into a temporary first. `commit_file`
in `lore-revision/src/commit.rs` pins its file write this way. `async-futures.md` §5 states the
rule.

### Consequences

- Good, because commit makes no copy of the write future, measured for a 3,000-file commit.
- Good, because no allocation is added.
- Bad, because each use is `unsafe` code that a later edit can make unsound, such as one that
  names the binding again, puts the `let` and its shadow in different blocks, or forgets the
  future. No lint rejects such an edit, so review must check it.
- Bad, because a test can't guard the saving. A size test shows that no combinator wraps the
  future, but it can't see a copy at the await. Only a new count shows a copy that a later change
  brings back.
- Neutral, because a commit's wall time is unchanged beyond noise on the measured workload, timed
  on the first implementation in [More Information](#more-information). The saving shows in the
  number of copies and in the share of instructions spent copying memory.

## Pros and Cons of the Options

### Await the call

- Good, because it is safe and plain.
- Bad, because the base awaited the write through its `Map`, which made 9,000 copies of the write
  future and the `Map` on a 3,000-file commit in `release` (20,136,000 bytes) on base revision 3530,
  and 6,000 in `release-lto` (7,176,000 bytes) on base revisions 3530 and 3540. A plain `.await` of
  the bare future wasn't measured. It takes the future as a value, as `pin!` does.

### Pin the call with `pin!` or `tokio::pin!`

- Good, because it is safe.
- Bad, because `pin!(call())` made one copy of the write future per file in `release-lto`, counted
  as [More Information](#more-information) describes. `tokio::pin!` wasn't measured. Its expansion
  moves the value into a local in the same way.

### Box the call

- Good, because it is safe, and the future is built in its allocation.
- Bad, because it adds a heap allocation per file, which ADR-00040 rules out on a per-item path.

### Pin the `let` binding in place with `Pin::new_unchecked`

- Good, because it made 0 copies of the write future in `release` and `release-lto`, counted on
  the implementation `commit_file` uses, as [More Information](#more-information) describes.
- Bad, because it needs `unsafe` and a safety argument at every use.

## More Information

Valgrind's DHAT tool in copy mode (`valgrind --tool=dhat --mode=copy`) counted the copies, and
attributes each to the code that made it. It ran the base and the change on the same input: a commit
of a 3,000-file tree to a local server, of files of 1 KB to 16 KB with compressible content. The
counts come from two implementations of the change:

- The first passed the repository context to the tracked write by value. It was counted against base
  revision 3530. The command's copies went from 857-861 K (376 MB) to 829-856 K (350-357 MB) in
  `release`, and from 321-331 K (71-73 MB) to 314-315 K (64 MB) in `release-lto`. The share of
  instructions spent copying memory and the wall time come from it.
- The second, which `commit_file` uses, has the tracked write borrow the repository context until
  the write completes. In `release`, against base revision 3530, it made 0 copies at the site. In
  `release-lto`, merged with base revision 3540, it made 0 copies at the site, against 6,000
  (7,176,000 bytes) on the base, and the command's copies went from 237.8-237.9 K (42.2 MB) to
  222.8-222.9 K (33.5 MB), in 3 runs of each. With `pin!(call())` in place of the in-place pin, it
  made 3,000 copies of 2,224 bytes of the write future at the site (6,672,000 bytes), one per file,
  and 225.8 K copies (39.9-40.0 MB) for the command.

Revisit the decision if the compiler starts to build a future that `pin!` takes in its final place.
Count the copies at each site then, and use `pin!` wherever it makes none.
