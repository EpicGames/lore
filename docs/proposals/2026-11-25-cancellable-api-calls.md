---
lep: 2026-11-25-cancellable-api-calls
title: Cancellable API Calls
authors:
  - mattias.jansson
status: Accepted
created: 2026-11-25
updated: 2026-12-13
---

# Cancellable API Calls

## Summary

A program that calls the Lore library can't stop a call it has started. It waits for the call to finish, or it ends its own process. This proposal adds cancellation to the C API for both synchronous and asynchronous calls. The caller creates a cancel token, passes it in the global arguments of one or more calls, and cancels the token from any thread. A cancelled call stops early and still ends the way every call ends: it delivers `LORE_EVENT_COMPLETE`, now with a new `LORE_ERROR_CODE_CANCELLED` status, and then `LORE_EVENT_END`. When the call completes, no work it started is still running, the memory the caller passed is free to reuse, and the library, the instance and its stores are ready for the next call in the same process. A cancelled call keeps what Lore keeps when a process dies part way through an operation: the stores and the state Lore records for an instance are consistent, while the instance as a whole can be part way between where it started and where the call was taking it. Cancellation is a request: a call that doesn't honor it yet, or is past the point where stopping is safe, runs to its end and reports its normal status. That lets each family of calls adopt cancellation separately, once it meets these guarantees. `lore_shutdown` stops the calls still running the same way, and its return value tells the caller whether every one of them completed.

## Motivation

Lore ships as a library for embedding into host programs: editors, build systems and asset pipelines. Those hosts run for hours and make many Lore calls. They need to stop one call and carry on: the user closes a dialog during a sync, a build step times out, or another part of the job fails and the clone it started is no longer wanted.

**The C API offers no way to stop a call.** The only mention of cancellation in `lore-capi/lore.h` is for `lore_shutdown`, which ends the whole library and "makes a best effort to cancel calls still executing safely", with the warning that a call it doesn't stop in time may still use the memory passed to it. An asynchronous call hands the caller nothing to cancel by: `lore/src/call_delegation.rs` spawns the call's task and drops its handle. A synchronous call blocks the calling thread until it finishes.

**Ending the process is the only workaround, and an embedding host can't use it.** Lore is built and stress tested for a process that dies part way through an operation: the next process starts clean and recovers what it finds on disk (`lore-storage/examples/store_stress`). A build tool that runs `lore` as a child process relies on this today. An editor that links the library has no process to end but its own.

**Stopping a call inside a live process isn't safe today.** The library assumes each call runs to its end. Stopping one early, by dropping its task, breaks that assumption in ways a fresh process never meets:

- *The caller's memory.* `lore_storage_put` reads the caller's buffer in place, on the premise that the call sends `COMPLETE` only after every task it spawned has finished (`lore/src/storage/put.rs`). `lore_storage_get` writes the caller's buffer, and the library waits for the buffers of a dropped call only at shutdown (`lore/src/storage/lent.rs`).
- *The event contract.* The code that sends `COMPLETE` runs after the command returns (`lore/src/call.rs`). A dropped call never sends it, while tasks that outlive the call keep sending events to the caller's callback.
- *Work that carries on.* Clone, sync, commit and reset run a producer task and a consumer task that the call only waits for (`lore-revision/src/repository/clone.rs`, `lore-revision/src/fs/realize.rs`). Dropped, the call stops waiting and both tasks run on: they write the rest of the working tree and keep the instance's write access, so the next call on that instance waits for a call its caller believes is over.
- *State a fresh process would reload.* A call dropped between two steps that belong together leaves the first step in memory. A branch switch moves the working tree and then records the new branch in a later step (`lore-revision/src/repository.rs`). The next call in the same process reads the half-recorded state, where a new process reads what reached disk.
- *The remote.* A request that changes the remote, such as a push or a lock, can take effect on the server after the call that sent it has stopped listening for the answer.

None of these is a defect while calls can't be cancelled. Each one is something a design for cancellation has to settle.

## Goals / Non-Goals

### Goals

1. **One way to cancel, for synchronous and asynchronous calls alike,** that changes no existing function signature, and no event or status of a call that doesn't use it.
2. **A cancelled call ends as every call ends.** It delivers `COMPLETE`, then `END`. Its synchronous form returns the status `COMPLETE` carries.
3. **Nothing of the call is left running when it completes.** After `COMPLETE`, no work the call started runs, reads or writes memory the caller passed, sends an event for the call after `END`, or holds the instance against the next call.
4. **The process carries on safely.** After a cancelled call, any further call in the same process behaves as it does in a new process started at that point.
5. **A cancelled call keeps what a crash keeps.** The stores, and the state Lore records for an instance, stay consistent. The reference of each call that can leave an instance part way says so.
6. **A cancelled call stops promptly.** The time from the request to `COMPLETE` depends on the work in flight when the request arrives, and not on the work the call had left to do.
7. **Calls adopt cancellation one family at a time.** The API and its contract can ship before every call honors a cancel, and a call that doesn't yet is still correct.
8. **Shutdown tells the caller whether the library is done with its memory.** `lore_shutdown` stops the calls still running, and reports whether each one completed.

### Non-Goals

- **Cancelling part of a call.** A token covers a whole call. A caller that wants to stop one item of a batch splits the batch.
- **Timeouts and deadlines.** A caller builds one from a timer and a token.
- **A bound on shutdown that the caller chooses.** `lore_shutdown` keeps its signature. A form that takes a bound is a separate change.
- **Cancelling a request the server is already carrying out.** Cancellation is a property of the client library. The server sees a request arrive or not arrive, as today.
- **The `lore` command line.** How `lore` answers an interrupt from the terminal is a detail of that program, which can use a token as any caller can.
- **The language bindings.** How a binding presents a token in its own idiom is a detail of that binding.
- **Finishing a cancelled call.** Lore doesn't promise that making a cancelled call again continues from where it stopped. Making clone, sync and the other calls that change an instance resumable is a later proposal.
- **Undoing a cancelled call.** A cancelled sync doesn't return the working tree to the revision it started from. See [What a cancelled call leaves](#what-a-cancelled-call-leaves).

## Proposed Design

### The cancel token

The C API gains a token type, three functions and one field:

```c
// A handle to a cancel token. Zero is never a token.
typedef uint32_t lore_cancel_token_t;

// Creates a token. Destroy it with lore_cancel_token_destroy.
lore_cancel_token_t lore_cancel_token_create(void);

// Asks every call carrying the token to stop. Returns at once.
void lore_cancel(lore_cancel_token_t token);

// Destroys a token. Calls still carrying it run on and can no longer be cancelled.
void lore_cancel_token_destroy(lore_cancel_token_t token);

typedef struct lore_global_args_t {
  ...
  uint32_t stats;
  // The token that cancels this call. Zero: the call can't be cancelled.
  lore_cancel_token_t cancel_token;
  uint64_t event_interval_ms;
  ...
} lore_global_args_t;
```

A caller creates a token, sets it in the global arguments of a call, and makes the call. To stop the call, it calls `lore_cancel` with the token. This is the same for the synchronous and the asynchronous form of every function, which addresses Goal 1: the token exists before the call starts, so a second thread can hold it while the first is blocked in a synchronous call.

- **A token is a handle, and not a pointer.** The library looks it up. A token that was destroyed, or never created, matches nothing: cancelling it does nothing, and a call given it runs as a call with no token.
- **One token can cover several calls.** Cancelling it asks all of them to stop. A host that starts several calls for one job cancels the job with one request.
- **A token stays cancelled.** A call that starts with a token already cancelled doesn't run its operation: it completes at once as cancelled. So a cancel that arrives just before the call starts isn't lost. The exception is a call that [ignores cancellation](#what-a-cancelled-call-leaves), which runs.
- **`lore_cancel` can be called from any thread,** including from inside the event callback, and more than once. It never waits for the call.
- **`lore_cancel` isn't safe to call from a signal handler.** A program that cancels on a signal hands the request to a thread first. A later release can lift this limit without breaking a caller.
- **Destroying a token only gives up the handle.** A call that carries the token runs on and can no longer be cancelled. A caller that wants its calls to stop cancels the token, then destroys it. Destroying is safe at any time and from any thread.
- **The library can use a handle again** once its token is destroyed. A caller that cancels a destroyed token can so reach a newer one, which the library makes unlikely and can't rule out.

### The contract of a cancelled call

`lore_cancel` is a request. The library never stops a call where it stands: a cancelled call stops at the next point the library has chosen as safe to stop at, lets the work it has in flight finish, and reports. Lore's server already cancels requests this way (`docs/developing/code-standards/async-futures.md`, Cancellation), and client calls adopt the same mechanism. The call answers the request through the events it already sends, which addresses Goal 2:

- The call keeps delivering events until it has stopped. Then it delivers `LORE_EVENT_COMPLETE` and `LORE_EVENT_END`, in that order, exactly once each. The synchronous form returns after `END`, with the status `COMPLETE` carried.
- A call that stopped early reports `LORE_ERROR_CODE_CANCELLED`. The name is new in `lore_error_code_t`; its value, 33, is the code Lore's cancelled error already carries (`lore-base/src/error.rs`). Per-item and per-entry terminal events that a call sends, such as the item events of the storage calls, report the same code for each item that didn't finish, and a call refused before it starts sends no item events.
- A call that finished before the request reached it, or that was past the point where stopping is safe, reports its normal status: success, or its own error. The caller always learns what happened, and `CANCELLED` always means the operation didn't run to its end.
- A buffer the caller lends to a call, for the library to read or to write, stays the caller's responsibility until `COMPLETE`, for a cancelled call as for any other. This makes one rule of the two `lore.h` states today: a buffer the library reads must live until `COMPLETE`, and a buffer the library writes must stay valid until `END`. The library copies every other argument before the call starts, as today. A synchronous call hands the memory back when it returns.

### What holds when a cancelled call completes

Three properties hold at `COMPLETE`, for a cancelled call as for any other.

**The call is quiet (Goal 3).** Every task the call started has ended, and every read or write it issued that touches the caller's memory has finished. The call no longer holds write access to the instance. `END` follows only when every event of the call has been through the callback, so the callback and its `user_context` aren't used for that call again. Work that belongs to the library and not to one call, such as a deferred flush of the stores or a notification subscription, carries on as it does today after a call that ran to its end, and holds what it holds today: the flush that follows a call keeps the repository lock, and at times a share of the instance's write access, until it is done (`lore-revision/src/repository.rs`). `COMPLETE` doesn't wait for that flush, after a cancelled call or any other.

**The process is consistent (Goal 4).** A cancelled call leaves the library usable: every call the caller could make before it, the caller can make after it. What the library holds in memory agrees with what reached disk, so the next call finds what a new process started at that point finds. A store the call used reads and writes as before. A connection to the remote the call used is ready for the next request, or is closed and opens again on next use; no request is left half sent and no answer unread. The call holds no lock, permit or exclusive access once it completes. The library writes records that belong together in one indivisible step: once it starts, the step finishes, and a cancel request waits for it. Writing the records of a commit is such a step, and so is recording the result of a request that changed the remote. Most such steps are a few writes. Some follow the size of the work: the records that end a sync follow the number of files it wrote, and a commit with layers commits each layer inside the step. Cleanup that a call owes, such as giving up exclusive access to a store or ending an operation on a virtual filesystem, runs whether the call finishes or is cancelled.

**The call stopped promptly (Goal 6).** Work that a cancel can stop, stops: the walk of a tree, the transfer of fragments, the writing of files. What the call still waits for is bounded by what was in flight: the item it was working on, such as a file it was writing, the I/O already issued, which no platform guarantees it can withdraw, a request to the remote that the library has sent and whose answer it must record, and the indivisible step it was in.

### What a cancelled call leaves

A cancelled call gives the guarantee Lore gives when a process dies part way through an operation, which addresses Goal 5:

- **The stores are intact.** Every fragment and every record a store holds is whole and readable, and nothing a store reported as written is missing.
- **What Lore records for the instance is consistent.** The records in the Lore directory, the anchor among them, agree with each other, and every later call can read them.
- **The instance as a whole can be part way.** Lore doesn't promise that the instance is as it was before the call, or as the finished call leaves it. A cancelled sync can leave a working tree that holds files of both revisions. A cancelled clone can leave an instance whose working tree holds only some of the revision's files. Nothing can promise more for the files of a working tree when a process dies, and cancellation promises the same.

Every call that honors cancellation has one of three outcomes:

| Outcome | Meaning | Examples |
|---|---|---|
| **No effect** | The call changed nothing that a later call can observe. | A status, a diff, a history query, a read from the stores |
| **Part way** | The call left part of its work in place. The stores and Lore's records are consistent. The instance is neither as it was nor as the finished call leaves it. | A clone, a sync, a branch switch, a reset |
| **Partial, reported** | The call applied some of a batch and reports which, through the per-item events it already sends. | The storage calls, the batch calls on revision trees (`lore_revision_tree_*`) |

Lore doesn't finish a cancelled call for the caller, and doesn't undo it. This proposal doesn't change what an operation leaves when it stops part way, and adds nothing for continuing from it: the instance is as it is after a process died there, and the caller treats it as such.

**What the reference states.** Every function a caller can pass a token to says in its reference whether a cancel stops it. A function that a cancel doesn't stop says whether that is by the rule for calls that ignore cancellation, or because it hasn't adopted cancellation. Functions adopt cancellation in steps (see [Adopting cancellation in steps](#adopting-cancellation-in-steps)), so this is how a caller learns which ones a cancel stops today. A call the service process runs is the exception until the last step (see [Calls the service process runs](#calls-the-service-process-runs)). A function that a cancel stops also states where the call can stop. A function with no effect says that a cancel changes nothing a later call can observe. Where a cancel can leave part of the work in place, the reference states what the call can leave, on disk and on the remote.

**Requests that change the remote.** A cancel that arrives before the library sends such a request stops the call without sending it. A cancel that arrives after waits for the server's answer, and the call records the result before it completes, so a cancel never makes the caller lose an answer that arrives. A cancel can't do more than that: where the connection fails after the server applied the request and before its answer arrived, the call reports that failure, as it does today with no cancel, and not the cancelled status, and the caller doesn't know whether the request took effect until it reads the remote. Where one call makes several such requests, it can stop between two of them. A call that sends per-item events reports through them which requests took effect. For any other call, the reference states what a cancel between two requests can leave on the remote. The exception is a pair of requests where stopping between them leaves the remote worse than either end, such as deleting a branch in order to create it again: the pair is one indivisible step. Making these calls repeatable, so that a second call finds what the first did on the remote and continues, belongs to the later proposal on resuming.

**A notification subscription** is the one call that stays open by design. Its `COMPLETE` says the subscription is in place, and its callback stays in use until `END`. Cancelling its token before `COMPLETE` stops the subscribing. Cancelling it after `COMPLETE` ends the subscription, as unsubscribing does, and `END` follows.

**Calls that ignore cancellation.** A call ignores its token when two things are true. It is short and bounded: it doesn't wait for a person, and its length doesn't follow the size of the repository or of a batch. And stopping it part way leaves something worse than letting it finish. Such a call consists almost entirely of one indivisible step. The token has no effect on it at any time: it runs to its end, and it runs even when its token is already cancelled. A host can so make its cleanup calls, such as closing a handle, with the token of the job it cancelled. A call that waits for a person honors its token while it waits.

### Calls the service process runs

This section describes the last step of [Adopting cancellation in steps](#adopting-cancellation-in-steps). Until that step lands, a relayed call doesn't carry its token to the service process, and no cancel message exists. The client checks the token before it relays the call, so a call given a cancelled token completes at once, as it does in the client's own process. A cancel that arrives once the call is relayed has no effect: the service runs the call to its end, and the caller sees a call that ignored the cancel.

With that step, where a client relays its calls to the service process, the token stays in the client. On `lore_cancel`, the client sends the service a cancel message for that call. The service cancels the call as if its own caller had asked, and the call's remaining events, `COMPLETE` included, travel back as today. All of the properties above hold for the caller: the client completes the call only when the service has. A client that disconnects doesn't cancel its calls, as today.

The cancel message is an addition to the protocol, and not a new version of it. A service process built before that step never reads the message: it runs the call to its end, and the caller sees a call that ignored the cancel.

### Shutdown

Tokens, and the calls that carry them, live as long as the library does. Shutdown is where the library gives up both, so this proposal has to say what shutdown does with a call still running and with its token. It is also the one place where the library already promises to cancel calls.

`lore_shutdown` keeps its signature and stops calls the same way, which addresses Goal 8. It asks every running call to stop, whether or not the call carries a token, ends every notification subscription, and waits for each call to deliver `END`. From that moment the library refuses new calls.

- **The wait for calls has a bound of 10 seconds.** The one bound covers every call, those on open storage and revision tree handles included, which shutdown already waits 10 seconds for today (`lore-capi/lore.h`). Closing the handles and flushing their stores follows the wait, and takes the time it takes today.
- **When every call has delivered `END`, shutdown ends the library** and returns zero. Nothing in the library uses the caller's memory or its callbacks any more. Shutdown destroys every token: after it, `lore_cancel` does nothing and `lore_cancel_token_create` returns zero.
- **When a call is still running at the bound, shutdown ends nothing.** It returns a value that says calls are still running. The library never drops a call where it stands, so those calls run on to a point where they can stop, and deliver `COMPLETE` and `END` as every call does. The library keeps refusing new calls, and the caller calls `lore_shutdown` again to finish. A host that is exiting can exit instead.
- **A call made once shutdown has begun doesn't run.** It completes at once with the shut-down error it reports today (`lore/src/call_delegation.rs`), and not as cancelled: the library is going, where a cancelled call leaves it usable.
- **Shutdown called from inside an event callback fails at once,** with a value of its own, and shuts nothing down: it would be waiting for the call it was made from.
- **Each outcome has its own return value:** ended, calls still running, called from a callback, and already shut down, which is what a second call reports today.

A call that ignores cancellation by [the rule above](#what-a-cancelled-call-leaves) runs to its end during shutdown too. Such a call is short, so it ends inside the bound. A call that doesn't honor cancellation yet can be long: see [Adopting cancellation in steps](#adopting-cancellation-in-steps).

### Adopting cancellation in steps

Because a cancel is a request, a call that ignores it is correct: it reports its normal status. This lets the work land in an order that keeps each release sound, which addresses Goal 7:

1. **The contract.** The token API, the cancelled status, the completion path that waits for a call to be quiet, and shutdown on that path. No call honors a cancel while it runs yet. A call given a cancelled token completes at once, unless it ignores cancellation by the rule above.
2. **Calls with no effect.** Queries and reads. These need the quiet property only.
3. **The storage calls and the revision tree calls,** which report per item.
4. **Calls that change the working tree and the instance:** clone, sync, branch switch, commit, reset, merge.
5. **Calls that change the remote:** push, branch create and delete, locks.
6. **Relayed calls.** The cancel message between a client and the service process, as [Calls the service process runs](#calls-the-service-process-runs) describes. Until this step, a cancel reaches only the calls that run in the caller's own process.

Until a function honors cancellation, its reference says that it hasn't adopted cancellation. The change that makes a function honor cancellation audits that function: the state it holds in memory, the records it writes and their order, and what holds at each point where it can stop. The points where it stops, the note in its reference and its tests all follow from that audit. The function's reference changes to say that a cancel stops it only when the function meets every property in this proposal, and tests show it. Shutdown gains with each step: a call that doesn't honor cancellation yet can outlast the bound, and shutdown then reports it.

### How the guarantees are tested

The store stress harness ends a process at a random point and checks what the next process finds. Cancellation gets the matching test in one process: cancel a call at each point where it can stop, check the three properties at `COMPLETE`, then run further calls in the same process and compare the outcome with the documented one. A call honors cancellation only once this test covers it. Shutdown gets the same test with calls in flight: the return value matches whether each call delivered `END`.

## Compatibility

- **Wire format** — N/A — the client/server wire format doesn't change.
- **Client/server protocols** — The protocol between a client and a Lore server doesn't change. The protocol between a client and the service process on the same machine doesn't change until the last step of the rollout: the call a client relays doesn't carry its token. That step adds a cancel message. The protocol's version doesn't change. The service process reads one message on a call's connection, the call itself (`lore/src/remote/connection.rs`), so a service built before that step leaves the cancel message unread and runs the call to its end. A newer service given no cancel message behaves as today.
- **On-disk format** — N/A — cancellation adds nothing to what Lore writes. A state a cancelled call leaves on disk is one a call that ran to its end, or a process that died, can already leave.
- **CLI and public API** — `lore-capi` gains `lore_cancel_token_t`, `lore_cancel_token_create`, `lore_cancel`, `lore_cancel_token_destroy`, the `cancel_token` field of `lore_global_args_t` and the error code `LORE_ERROR_CODE_CANCELLED`. The field is 32 bits wide and takes padding the structure already has: `stats` is a 32-bit field followed by the 64-bit `event_interval_ms`, which leaves four unused bytes between them where a 64-bit integer aligns to eight bytes. The structure keeps its size, and every existing field keeps its place. `lore.h` already tells callers to zero every byte of a structure, and that a release can add a field in padding: a caller built against an earlier header that did so passes zero, and its calls can't be cancelled, as today. A caller that left the padding unset passes whatever those bytes held as its token, which `lore.h` already excludes from the promise of unchanged behavior. No existing function changes its signature. The rule for a buffer the library writes, a `lore_bytes_mut_t`, moves from `END` to `COMPLETE`: a caller that keeps the buffer until `END` stays correct. A caller that never sets a token receives the same events with the same statuses, except at shutdown. Every call now waits to be quiet before `COMPLETE`, so `COMPLETE` arrives later than today for a call that today sends it while work it started still runs. `lore_shutdown` keeps its signature. A caller that shuts down with calls still running sees three changes: those calls complete as cancelled where they honor cancellation; where one of them outlasts the bound, shutdown returns a value that says so and leaves the library in place for a second call to `lore_shutdown`; and that call is no longer stopped where it stands. Shutdown's non-zero return values become distinct: calls still running, called from a callback, and already shut down. A caller that follows today's documentation, and shuts down once every call has completed, sees no change. The `lore` command line doesn't change. The language bindings don't change: a binding exposes the token when it adopts it.

## Non-Functional Considerations

- **Concurrency** — A cancel request can race with the call finishing on its own. The call resolves the race once: it reports `CANCELLED` only where it stopped early, and its normal status otherwise. Calls that share a token stop independently and complete in any order. A cancelled call gives up its write access to the instance before `COMPLETE`, so a call queued behind it waits no longer than it does behind a call that ran to its end: for the flush that follows the call, where that flush holds the repository lock or write access. Shutdown can race with a call that is starting: the call either runs and is asked to stop, or doesn't run and reports the shut-down error. Concurrent calls that don't carry the token aren't affected: where a cancelled call and another call wait on the same piece of work, such as one fetch of a fragment both need, the other call still gets its result.
- **Memory** — Preserved. A call carries a fixed, small amount of state for its token. The library keeps a table of live tokens, whose size follows the number of tokens the caller holds.
- **Statelessness** — The token table is new process-level state. It holds no repository data and nothing survives the process. A caller that never destroys its tokens grows the table.
- **Determinism** — When a cancel request lands depends on timing, so which outcome a call reports can differ between runs. Each outcome is deterministic in what it guarantees.
- **Latency of a cancel** — The work in flight bounds it, as [What holds when a cancelled call completes](#what-holds-when-a-cancelled-call-completes) describes. The longest wait is for a request to the remote whose answer the call must record: the call waits for that answer as long as an uncancelled call does.
- **Cost for a call that isn't cancelled** — Every call ties the tasks it starts to itself and waits for them before `COMPLETE`, whether or not it carries a token. A call that isn't cancelled does the work it does today, plus that bookkeeping.

## Migration Plan

N/A — no breaking changes, no migration required.

## Security Considerations

Cancellation doesn't change the trust model. A token is valid only inside the process that created it, and any code in that process can already call `lore_shutdown`, which stops every call. A token is a small integer, so code in the process can guess one: it gains nothing that it couldn't do by calling the library directly.

In the service process, a client can cancel only a call it made: the cancel message travels on the connection that carries the call. One client can't cancel another's call.

A cancelled call can leave a lock held on the server, or some of a set of branches created, as a process that dies can today. The caller finishes or reverses it with a further call, as after a crash. A server or a crafted repository gains no new way to make a client misbehave: the server doesn't see a cancel, and no data it sends decides whether one is honored.

## Privacy Considerations

No implications. Cancellation makes no new data visible to a server, a peer or a telemetry pipeline. A cancelled call logs and reports its status as a failed call does today, with the new code in place of an error. It doesn't change what can be deleted, redacted or expired.

## Risks and Assumptions

**Assumptions**

- **Assumption:** Every task and every I/O operation a call starts can be attributed to that call, so the call can wait for all of them before `COMPLETE`. — *invalidated if:* some work a call starts can't be tied to it without changing how the library schedules work in general.
- **Assumption:** The steps that must be indivisible are short next to the work a cancel stops: a few writes to the mutable store or one request to the remote in most calls, and the closing records of a sync or the layers of a commit in the longest. — *invalidated if:* an indivisible step makes up most of a long call, so that cancelling the call saves little.
- **Assumption:** A state that a cancelled call leaves on disk is one a process that dies, or a call that fails, can leave today, which Lore already handles. A cancelled call returns the way a failed call returns, so it also writes what a failed call writes on its way out. — *invalidated if:* a call can be cancelled at a point where what is on disk differs from anything a process that dies or a call that fails leaves.
- **Assumption:** Hosts need to stop long calls, and can let short ones finish. — *invalidated if:* a host needs to cancel a call that the rule in this proposal makes ignore cancellation.

**Risks**

- **Risk:** A call honors cancellation while one of its paths still breaks a guarantee, and a host corrupts an instance by cancelling. — *mitigation:* a call honors cancellation only once the in-process cancel test covers it, and until then it ignores the request.
- **Risk:** Waiting for a call to be quiet makes `COMPLETE` late, or never arrive, where a task of the call doesn't end. — *mitigation:* the same wait applies to calls that aren't cancelled, so the existing test suites exercise it on every call from the first step of the rollout.
- **Risk:** Callers treat `CANCELLED` as "nothing happened" for a call whose outcome is partial. — *mitigation:* the reference of each such function states what a cancel leaves, and the per-item events report what was applied.
- **Risk:** The rollout stops part way, and hosts have a token that only some calls honor. — *mitigation:* the order puts the long-running calls hosts most need to stop, clone and sync, in the fourth step and not the last, and the reference of each function that doesn't honor cancellation yet says so.
- **Risk:** A host reads the "calls still running" return from shutdown as a failure it can ignore, and frees memory a call still uses. — *mitigation:* the value is distinct, the reference for `lore_shutdown` states what it means for the caller's memory, and the call it refers to still delivers `END`. Today the caller gets no signal at all.
- **Risk:** A call stops only where the library placed a point to stop at, so a call with too few of them answers a cancel late. — *mitigation:* each family measures the time from the request to `COMPLETE` before it honors cancellation.

## Drawbacks

- Every operation that changes state now has a second way to end, which each change to that operation has to keep working.
- A cancelled call that is waiting for the remote's answer doesn't return at once, which a user can read as the cancel not working.
- A cancelled call puts work on the caller: a host that cancels a sync has to decide whether to sync again or leave the instance between revisions, and a host that cancels a clone has to remove the instance or clone over it.
- Lore keeps nothing of a cancelled call's work for the next attempt beyond what the stores hold, so cancelling a large clone and starting it again can fetch everything again.
- Until the rollout finishes, a host can't tell from the API alone whether a call will stop, and has to read the reference of each function for its release.
- A host can't tell at run time whether a call ignored a cancel or finished before it arrived, since both report the call's normal status.
- Shutdown waits up to 10 seconds where a call doesn't stop, a host can't change that bound, and a host that needs the library ended has to call shutdown again.

## Alternatives Considered

### The library returns a call id

Each asynchronous function returns an id for the call it started, and `lore_cancel` takes that id.

*Rejected because:* a synchronous function returns only when the call is over, so it can't return an id to cancel by. The asynchronous functions return `void` today, so returning an id changes the signature of every one of them. Delivering the id in a first event avoids both, and leaves a window between starting the call and receiving the id in which the caller can't cancel.

### The caller chooses a call id

The caller puts a number of its own in the global arguments and cancels by that number.

*Rejected because:* a cancel that arrives before the call has registered its number has nothing to act on, and the library can't remember numbers it has never seen without keeping them forever. The caller also has to keep its numbers unique across threads. A token the library creates solves both, at the cost of two more functions.

### A 64-bit token

The token is 64 bits wide, so the library never uses a value twice and a cancel of a destroyed token can't reach a newer one.

*Rejected because:* `lore_global_args_t` has no eight unused bytes, so the field has to grow the structure, and `lore.h` allows a release to add a field only in a structure's padding. Every caller would have to be rebuilt. Passing the token outside the global arguments avoids that, and needs a third form of every function. The case the wider token protects, cancelling a token after destroying it, is a mistake in the caller.

### The callback's return value cancels the call

The event callback returns a value, and a non-zero value stops the call, as the progress callbacks of libgit2 do (see [Prior Art](#prior-art)).

*Rejected because:* the callback returns `void` today, so this changes the type every caller implements. It also only works while events flow: a call that is waiting on the remote, or walking a tree with nothing to report, gives the caller no moment to ask.

### Stop a call by dropping its task

Cancelling aborts the call's task where it stands, and the library fixes each place that breaks.

*Rejected because:* it gives the caller no signal for when the call's work has really stopped. The event contract and the rule for the caller's memory both depend on that signal. It also makes every point where a call waits a possible end of the call, which tests can't cover exhaustively, where this proposal's indivisible steps limit the points at which a call can stop.

### Shut the library down and start again

A host that needs to stop a call calls `lore_shutdown`.

*Rejected because:* shutdown is terminal: the library refuses every call after it (`lore/src/call_delegation.rs`). It also stops every call, not one.

### Run Lore in a separate process (status quo)

A host that needs cancellation runs the `lore` program, or relays its calls to the service process, and ends that process to cancel.

*Rejected because:* it takes away what embedding the library is for: handles that stay open across calls, the stores kept loaded, and events delivered in process. Ending a service process also ends the calls of every other client it serves.

## Prior Art

- **SQLite** offers `sqlite3_interrupt`, callable from any thread while a statement runs. The statement returns `SQLITE_INTERRUPT` and its transaction rolls back (<https://www.sqlite.org/c3ref/interrupt.html>). This proposal borrows the shape: a request from another thread, answered by the call's own status. Lore can't roll back a working tree as cheaply as a database rolls back a transaction, so it gives the guarantee it gives after a crash instead.
- **gRPC** lets a client cancel a call and reports the status `CANCELLED`; it notes that the server may already have done the work (<https://grpc.io/docs/guides/cancellation/>). This proposal takes the same position on the remote: cancelling doesn't undo a request the server has received.
- **.NET** separates the token from the operation: a caller creates a `CancellationToken`, passes it to any number of operations and cancels them together, and each operation decides when it can stop (<https://learn.microsoft.com/dotnet/standard/threading/cancellation-in-managed-threads>). Go's `context` does the same (<https://pkg.go.dev/context>). The token in this proposal follows that model, which also makes the language bindings direct.
- **Git's library, libgit2,** cancels through the return value of its progress callbacks: "Return a value less than zero to cancel the indexing or download" (<https://github.com/libgit2/libgit2/blob/main/include/git2/indexer.h>). This works where callbacks fire often and is the model [The callback's return value cancels the call](#the-callbacks-return-value-cancels-the-call) rejects for Lore.
- **Linux `io_uring`** offers a cancel request for an operation in flight and documents that it may not succeed, because the operation can have progressed too far to be cancelled (<https://man7.org/linux/man-pages/man3/io_uring_prep_cancel.3.html>). Lore's file I/O has the same limit, which is why a cancelled call waits for the I/O it issued instead of withdrawing it.

## Unresolved Questions

None.
