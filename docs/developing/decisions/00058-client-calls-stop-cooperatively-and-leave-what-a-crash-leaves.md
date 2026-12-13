---
status: accepted
date: 2026-12-04
amended: 2026-12-11
---

# ADR-00058: Client calls stop cooperatively, and a cancel leaves what a crash leaves

## Context and Problem Statement

The [cancellable API calls proposal](../../proposals/2026-11-25-cancellable-api-calls.md) gives a C
API caller a token that asks its calls to stop, and leaves to implementation how a call stops and
what it promises when it does. A Lore server already stops a request cooperatively: the request
carries a cancellation on its execution context, and its work stops at its next check
([Cancellation](../code-standards/async-futures.md#9-cancellation)). A client command had no
cancellation, and the library assumed every call runs to its end.

How does a client call stop, what does a cancelled call leave on disk, on the remote and in the
process, and how does a command come to honor a cancel?

## Decision Drivers

- After `LORE_EVENT_COMPLETE`, no work of the call runs, and the memory the caller lent is free.
- The next call in the same process behaves as in a new process started on the same disk.
- What a cancel leaves is something Lore already handles: what a process that dies there leaves.
- Every place a call can stop is chosen and tested, not every await.
- Commands adopt cancellation one at a time, and a command that has not is still correct.

## Considered Options

- Drop the call's future, or abort its tasks, and fix each place that breaks
- Stop cooperatively on the existing cancellation, at checks the command places
- Roll back the work of a cancelled call

## Decision Outcome

Chosen option: "Stop cooperatively on the existing cancellation, at checks the command places",
because it is the only option that tells the caller when the call's work has stopped, and it reuses
the mechanism the server already tests.

- **A call stops cooperatively.** Cancelling a token cancels the call's `Cancellation`. The command
  stops at its next check, waits for the work it has in flight, and returns `Cancelled`. The call
  then completes as every call does. The library neither drops a call's future nor aborts its
  tasks because of a cancel.
- **A command stops one of its own tasks outright only where it shows that is safe.** The task
  only reads, such as a tree walk that writes nothing or a fetch whose result nobody uses. A task
  that can have a file operation in the I/O engine, a store write or a request to the remote in
  flight is never stopped this way. Each such site says why in its documentation and has a test.
- **Amended 2026-12-11:** **A call gives up a wait for a lock at a cancel, only where the wait
  holds nothing part way.** Giving it up leaves the lock as if the call had never waited for it.
  The call itself is not dropped: it returns `Cancelled` and completes as every call does. A wait
  that holds something part way, such as a place in a queue that later callers depend on, runs to
  its end.
- **A cancel leaves what terminating the process leaves.** On disk and on the remote: the stores
  intact, the instance's records consistent, the instance as a whole possibly part way. In the
  process: the library consistent and usable. The stores, the connections to the remote, the
  state loaded for an instance, locks and permits are usable by the next call and agree with disk.
  A cancelled command also runs what its failure path runs on the way out. Resuming a call,
  recording that a call was interrupted, and changing what an operation leaves to make it better to
  continue from are not part of this decision.
- **Each command audits its own state and consistency when it gains support for cancellation.**
  The audit reads the code the change is based on, covers every path and task of the command, and
  produces the command's consistency statement: what holds when it returns cancelled. The checks,
  the reference note and the tests follow from it. No command honors a cancel on the strength of
  another command's audit. A command that has not been audited runs with no cancellation on its
  execution context, so the checks in the code it shares with others do not stop it.

### Consequences

- Good, because `COMPLETE` marks the end of the call's work for a cancelled call as for any other.
- Good, because the places a call can stop are few, named and tested.
- Good, because a command that does not honor a cancel yet reports its normal status, which is
  correct.
- Bad, because a cancel takes as long as the work in flight and the stretch that must run to its
  end, which for a sync's records grows with the files it wrote.
- Bad, because every command needs its own audit before it honors a cancel.

## Pros and Cons of the Options

### Drop the call's future, or abort its tasks

- Good, because a cancel takes effect at once.
- Bad, because every await becomes a place the call can end, which no test covers exhaustively.
- Bad, because the engine runs a file operation to its end whether or not anyone waits, so the
  caller learns of no moment at which the call's work has stopped.

### Roll back the work of a cancelled call

- Good, because a cancelled call would leave the instance as it was.
- Bad, because a working tree cannot be rolled back as cheaply as a database transaction, and a
  process that dies gets no such guarantee either.

## More Information

[Cancellation](../code-standards/async-futures.md#9-cancellation) holds the rules for placing a
check in a client command and the questions of the audit.
