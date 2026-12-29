# Lore code review standards

How to review a change to Lore.

## Guidance

Each finding cites the rule it breaks. What `cargo fmt` or `cargo clippy` enforces isn't a finding. Review against:

- The standards for [design](engineering-principles.md), [errors](errors.md), [logging](logging.md), [task spawning](tasks.md), [async code](async-futures.md), [tests](testing.md), and [comments and docs](comments.md).
- The [glossary](../../glossary.md) and [Lore vocabulary](../doc-standards/canon/language.md#lore-vocabulary-not-git-isms) for terms.
- The [system design](../../explanation/system-design.md) for the model a change must keep, such as that the ignore file filters what's staged and committed, and the view filters what's materialized.
- The accepted ADRs in [decisions/](../decisions/README.md).
- The [doc review checklist](../doc-standards/operational/review-checklist.md) for docs pages.

## How to review

Performance comes first, including allocation size and count: check every part of the change against [Performance](#performance).

Review adversarially, in a session that didn't write the change, from the code, not from assumptions, memory, or the description. Edit no file. Verify earlier findings: they aren't conclusions. Don't report a settled decision as a finding, except for a missing ADR: ask about it.

1. Read every standard [Guidance](#guidance) names, in full and in this session, and the system design sections and ADRs for the area.
2. Read each changed function, type, and doc page in full, the code the change calls and is called from, and other references where needed.
3. Verify every claim in comments, docs, tests, and the commit message against the code and measurements.
4. Flag code that does less than, more than, or other than the description, or the proposal, spec, or doc it implements. Search `docs/proposals` for one.
5. Flag a caller, variant, or provider the behavior reaches that the change misses, and anything left out with no follow-up named in the description.
6. Flag code, comments, and docs longer than needed or unrelated to the intent. Name the split where parts can land on their own.
7. Check against each standard [Guidance](#guidance) names, and every section below, [irreversible changes](#irreversible-changes) above all.
8. Flag a departure from an accepted ADR with no superseding ADR in the change, a superseded ADR whose `status` isn't updated, and a decision that's hard to reverse or sets a pattern for later code with no ADR in the change or a named follow-up.
9. Flag a change to shipped behaviour, including server, auth, storage, and data structures, with no note of the right `type` in `docs/release-notes/`. An entry in `docs/release-notes.md` doesn't count.
10. In async code, check that a restructured loop, `select!`, or match keeps its error precedence, draining, and channel-close semantics.
11. In server-reachable code, flag a loop sized by the repository, its history, or client input with no check for [cancellation](async-futures.md#9-cancellation), and a check after a write later steps depend on.

## Irreversible changes

Escalate only these to a human reviewer. Once released, only a migration can undo them.

1. **Protocol.** `*.proto` files and the QUIC wire format, not server-internal QUIC handling such as sockets, endpoints, and connection routing.
2. **Serialized and immutable data.** Anything in the immutable store or `.lore/` files, such as `StateData`, `NodeBlockData`, and `Metadata`.
3. **Thresholds and limits.** Chunking parameters (`FRAGMENT_SIZE_*` in `lore-storage` and `lore-base`), the compression algorithm or default mode, and fragment flags.
4. **Public C API.** The `extern "C"` surface, `lore-capi/lore.h`, the cbindgen config, the event contract, and FFI error codes.

In the escalation comment, name each step from the merge to the point where a revert no longer undoes the change: the code, the data or peer it affects, and where the data is written or the peer depends on it. If you can't, don't escalate.

Then say which is missing: how old and new readers and writers handle each other's format, how existing data or peers migrate, the client and server ship order, or the rollback after new-format data is written.

Report anything else as a finding, since a revert can undo it: security, authentication, authorization, destructive commands, `--dry-run` behavior, change size, a missing LEP, and blocking findings.

## Performance

Focus on code repeated per fragment, file, node, request, or connection, established from the callers. Code that runs once per process, client command, or C API call isn't a finding. Flag:

- Allocation per iteration where per request would do: `to_vec()`, vec `clone()`, `format!`, `collect()`, a collection built in a loop. Say whether to hoist, reuse, or borrow.
- A collection, channel, or accumulator with no limit, sized by remote input, file count, or file size. Name the input.
- Tasks or futures per file, node, or change with no cap on how many run at once. Name the semaphore or bounded stream to use.
- A tree walked, or a list sorted or searched, more than once where one pass would do.
- A changed limit, budget, buffer or chunk size, flush point, channel capacity, batch size, or concurrency cap. State the new ceiling.
- A whole-object read that replaces streaming or has no size limit.
- One server call that becomes several, or moves into a loop.
- Work in the wrong place ([Where work runs](tasks.md#where-work-runs)): library file IO outside `lore-io`, a blocking OS call made directly in `async`, a network client on the core runtime.
- Anything but a short blocking OS call in `lore_spawn_blocking!`, CPU work above all.
- CPU work with no cap on what drives its time. A cap on bytes doesn't bound super-linear work such as a diff. Name the input and the fallback for an oversized one.
- A lock held across `.await`.
- Independent IO or server calls run in sequence that could run concurrently.
- A value recomputed in a hot path, such as a hash, parse, or path join.

## Simplicity, reuse, and modularity

Flag:

- A function or type that duplicates existing code, perhaps under another name. Search by parameter and return types, callers of what it wraps, doc comments, and the crate's module list.
- Code repeated in the diff, or between it and existing code. Name the helper to use or add.
- New code above the lowest crate that can hold it: `lore-base` for paths, strings, retry, allocation, and error types, `lore-io` for file IO, then the domain crate.
- A new function where existing code could be generalized, unless the general form costs performance on a hot path and the doc comment says so, and functions that differ only in a parameter, error type, or constant.
- Code a simpler form would replace: dead code, an abstraction with one user, an unset parameter or option, an unreachable branch.
- A string or integer where an enum or newtype would make invalid values impossible.
- A change at the wrong layer: a caller hiding a fault in its callee, a special case where the general code should change, logic in a crate or module that doesn't own it.
- A function with several jobs, a struct with unrelated state, or a type callers can't use without parts they don't need.
- An API that exposes internals.

## Risk-adjusted testing

Key business logic needs every edge case and error path tested: flag one that isn't. It's code where a wrong answer corrupts data, loses work, or admits the wrong caller: content addressing, chunking, compression, fragment and pack formats, merges and conflicts, branch and revision state, the name table, locking, auth, protocol encoding, and error code allocation. Trivial code needs little or no testing: accessors, mechanical conversions, forwarding. Flag:

- By [What a change tests](testing.md#what-a-change-tests), a fix with no test that fails without it, or whose test the description doesn't name, a behavior change with no test, and a variant the change reaches that no test runs.
- A change that needs a [suite run by hand](running-tests.md#suites-run-by-hand) and whose description doesn't report the run.
- Tests that add no assurance: `is_ok()` where the value matters, an assertion on error text instead of error type, or a test of trivial code alone, such as a getter returning what a setter set.

## Reporting findings

Start with two parts, without which the report doesn't count:

- **Read:** each standard, system design section, and ADR read in this session.
- **Performance:** each path checked, its cost and allocations against the base, and what was found, or that no changed code repeats.

Give each finding its location, the rule it breaks, a concrete failure, and the fix. Someone without the review's context must be able to make the fix from it: name the function, the input that fails, and what to change. Where several fixes are reasonable, give them and recommend one. Put questions about settled decisions last.

Report only on code the change adds or changes, and existing code whose behaviour it affects. Group by severity, most severe first:

- **High.** A wrong result, lost or corrupted data, a hang, unbounded resource use, or a broken contract.
- **Medium.** A cost on a hot path, a missing test for business logic, or a broken rule with a concrete effect.
- **Low.** A simplification, a missed reuse, or a cost off the hot path.
- **Nit.** Wording and terms. A claim the code contradicts is Low or above.
