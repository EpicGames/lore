---
lep: 2026-12-10-usage-accounting-hooks
title: Usage Accounting Hooks in Lore Server
authors:
  - Peter Lockhart
status: Accepted
created: 2026-12-10
updated: 2026-12-18
---

# Usage Accounting Hooks in Lore Server

## Summary

An operator running Lore Server can register hooks: their own code, which the server runs when something happens, such as a push. Hooks are how an operator would track how their server is used, but today they can't see which client application made a request, what a push changed on its branch, when someone takes locks, or how much data each person moves in each repository. This proposal gives hooks that information: the user agent, which is the name and version a client sends; the branch's latest revision before and after each push; a report whenever someone is granted new locks; and each user's data transfer totals per repository, every hour by default and when the transfer ends. The server doesn't wait for these hooks to finish, so tracking usage doesn't slow anyone's work. These changes form one proposal because none is enough for usage accounting alone. The user agent tells people from build machines and servers in the push, lock and storage records, and a record of pushes needs what actually landed. Together they change the hook API once rather than four times.

## Motivation

An operator wants to know how their Lore Server is used: whether people or build machines drive the load, which client versions are still in use, who is working on what, and which repositories cost the most to serve. Hooks are where an operator runs their own code, but today they can't answer these questions:

- **They can't tell clients apart.** A hook knows the user but not the application, so a person at their desk, a build machine and an editor plugin under one account all look the same.
- **A push hook can't see what a push changed.** It sees the revision the user sent, but not where the branch was before the push, nor the revision that landed when the server merged the push into a branch that had moved on, so it can't count what each push changed.
- **They don't see locks.** Taking locks is a sign that someone is actively working in a repository, and no hook hears of it.
- **They don't see data transfer.** Bytes sent and received are the main measure of how much a repository is used and what it costs to serve. Splitting the server's metrics by user and repository isn't a way around this: the metrics system would keep a series for every pair, growing with the user base.

## Goals / Non-Goals

Hook points, handlers and hook contexts work as [Hook system config](../reference/lore-server-config.md#hook-system-config) and the `Hook` trait in `lore-server/src/hooks/traits.rs` describe.

### Goals

1. **G1 — Hooks identify the client.** Every hook context carries the client's user agent, the string a client sends to name its application and version, as the client sent it to this server, whenever the client sent a valid one. Metric labels don't change.
2. **G2 — A push post-handler sees what the push changed.** The `BranchPush` post-handler sees the branch's latest revision before and after the push, as well as the revision the client sent.
3. **G3 — Lock acquisitions reach hooks.** A hook can act on every acquisition that grants a branch new locks, not counting locks it takes over from another branch.
4. **G4 — Data transfer reaches hooks.** A hook learns, per user and repository, how many fragments clients got, put and copied, and how many bytes they sent and received, through the two current storage protocols: the `lore-storage/0.4` protocol over QUIC or a Unix domain socket, and the gRPC `lore.storage.v1` service.
5. **G5 — Accounting doesn't slow requests.** The server never awaits a post-handler, so a post-handler never fails a request. It can delay a request only through the command hook's concurrency limit, which pre-handlers share (*Risks and Assumptions*). Counting storage traffic adds no measurable latency to gets and puts, and a server with no storage usage hook keeps no storage totals. Metric cardinality doesn't change.

### Non-Goals

- **How clients choose their user agent.** This proposal passes on what the client sends. What the CLI, SDK and C API put in it is a separate decision.
- **Enforcing quotas in the request path.** The new hook points dispatch post-handlers only, so a hook can account for usage but not refuse a lock or a get. A hook that needs to refuse work still uses the pre-handlers of the existing points.
- **Unlocks, lock queries and lock status.** Only acquiring a lock fires a hook.
- **Storage at rest.** This proposal counts data moved, not data stored: not a repository's size, deduplicated size, or size by revision or branch.
- **The older storage protocols.** The `urc/0.2` QUIC protocol and the deprecated `urc.rpc` storage service report no storage usage.
- **A new hook implementation.** The stock `loreserver` binary registers one hook, the [command hook](../reference/lore-server-config.md#command-hook), which runs an operator's program at the hook points they choose. This proposal ships no other hook. It extends the command hook to reach the new surface (*The command hook*), and operators build other hooks against the API it extends.

## Proposed Design

### Overview

An operator's hooks gain four things:

- Every hook learns which client application made the request, from the user agent the client sends to name itself and its version.
- The hook that runs after a push sees the branch's latest revision before and after the push, so it can see everything the push changed, including when the server merged it.
- A new hook runs each time a branch is granted locks it didn't already hold or take over from another branch, and learns how many.
- A new hook receives a summary of storage traffic for one user in one repository: how many fragments the client downloaded, uploaded and copied, and how many bytes went each way. The span it covers is a *usage window*: one user's access to one repository through one connection or call. The hook runs once every *report interval*, an hour by default and configurable, while the usage window stays open and when it ends, whenever there is something to report, not once per fragment.

The stock binary's command hook reaches all four, so an operator can use them without building a hook of their own.

Every hook point shares one hook context. The user agent, which every point has, becomes a field of it. Values that only one hook point has go in the context's string metadata under named keys, as the branch name does today, so a lock or storage context carries nothing about pushes. The server doesn't await any of them, so none holds up its answer to the request. A server that registers no storage hook does no extra work on gets and puts.

### The client's user agent on every hook context (G1, G5)

`HookContext` gains a user agent field, set wherever Lore Server knows the client's user agent, and absent otherwise.

- **The value is what the client sent.** Lore Server doesn't normalize it or map it to `unknown`. It keeps values of at most 256 bytes of printable ASCII. These are the limits Lore Server already applies to `ClientIdentify`, the command a client sends to name itself over QUIC (`USER_AGENT_MAX_BYTES` in `lore-server/src/protocol/client_identify.rs`). On both transports, it treats any other value as absent, so a malformed header never fails a request.
- **Captured per connection or request.** On a `lore-storage/0.4` connection, over QUIC or the Unix domain socket, Lore Server takes the value from `ClientIdentify`, and a later `ClientIdentify` on the same connection replaces it. For gRPC, it captures the value from the `user-agent` header once per request, only when a hook is registered for the request's hook point. Requests without a registered hook do no extra work, apart from the requests a server forwards to a peer, below.
- **Forwarded requests carry it.** A server that forwards a request to a peer (`grpc/forwarded_requests.rs`) captures the client's user agent for each forwarded request at a hook point (`BranchCreate`, `BranchDelete`, `RepositoryCreate` and `Lock`), under the same limits, whether or not it has a hook of its own, since the peer's hooks are the ones that see the request. It sends the value to the peer in an `on-behalf-of-user-agent` header, beside the `on-behalf-of-*` headers that carry the caller's identity, and the peer applies the same limits. The forwarded request's own `user-agent` header names the forwarding server's gRPC client, so the peer never takes the user agent from it. A request from a peer running an earlier release carries no such header, and reaches the hooks without a user agent.
- **Metrics don't change.** Metric labels keep the form they have today, so their cardinality doesn't change.

### What a push changed, on the `BranchPush` post-handler (G2)

The `BranchPush` post-handler's context gains two revisions, as metadata entries holding each revision's hash. The previous latest is the branch latest the push replaced: the latest the server found on the branch when it moved it, or zero when the push created the branch. The new latest is the branch latest the push left: the client's revision after a plain push (or the server's copy of it, when the server wrote it again with a corrected revision number), or the merge revision the server built after a fast-forward merge ([Conflict handling and merging](../explanation/system-design.md#145-conflict-handling-and-merging)). `revision_number()` is the new latest's number, as it is today. `revision()` stays the client's revision, so existing hooks see no change, and the pre-handler and post-handler agree on it. A hook that diffs the new latest against the previous latest sees everything the push changed on the branch, whether the push carried one revision or several, the server merged it, or it was forced. Diffing a revision against its `parent_self` instead would show only the last of several pushed revisions. The new latest differs from `revision()` when the server merged the push, or wrote the pushed revision again with a corrected revision number. Both `BranchPush` handlers, in `lore.revision.v1` and the deprecated `urc.rpc`, behave the same way.

### A `Lock` hook point (G3, G5)

`HookPoint` gains `Lock`. Its post-handlers run once per successful acquisition for each branch granted new locks. They run on the server whose lock store acquired the locks. A request may name resources on several branches. The hook is tied to the acquisition outcome rather than a specific RPC. In today's lock service, this means a successful `Lock` or `AdminLock` call. An administrator uses `AdminLock` to lock on behalf of another user. The count includes only locks newly granted to the holder branch. Locks the branch already held and locks moved to it from another branch don't count. An acquisition that grants no new locks or fails fires nothing. `Lock` dispatches no pre-handler or response handler.

The context carries the repository, the holder branch, the user the lock is held for as its user, the user agent, the correlation ID, and two metadata entries: the number of locks newly granted, and the user ID of the caller who made the request. The caller is the user for a `Lock` call, and the administrator for an `AdminLock` call on behalf of another user, so a hook can credit the lock to the holder and the request to whoever made it. The context carries the count, not lock keys or paths, so a lock of many files doesn't copy every path into each hook's context.

**Successor locks.** The accepted [successor locks proposal](2026-06-19-successor-locks-unmergeable-files.md) adds a second lock service and later serves today's service from the same store. The `Lock` hook point covers both services:

- On the new service an acquisition is a stream that works as a transaction: it ends with a confirm that holds every reservation or a close that cancels them. A confirmed transaction fires the hook once, with the number of locks it newly granted. A single lock request within the stream never fires it, and neither does a cancelled stream.
- A lock on a file reached through a link is held in the repository that owns the file. The hook's repository is still the repository the request named.
- A transaction that only moves locks to the branch fires nothing. Concluding a session, a lease expiring and a force-release don't fire `Lock`. A hook point for releases would be a separate proposal.
- Serving today's lock service from the new store doesn't change what the hook reports.

### A `StorageUsage` hook point (G4, G5)

`HookPoint` gains `StorageUsage`. Its post-handler receives a usage window's totals, one metadata entry per total in the table below, once every report interval while the window is open and when it ends (*Firing*).

**Usage windows.** A usage window is one of:

- One authorization on a `lore-storage/0.4` connection, from the `Authorize` command that starts it to the one that stops it, or to the end of the connection. A connection can hold several authorizations, each with its own repository and user ([Pipelining and multiplexed sessions](../explanation/system-design.md#182-pipelining-and-multiplexed-sessions)), and each is its own usage window. This covers the protocol over QUIC and over Lore Server's Unix domain socket, which serves the same protocol ([Container sockets](../reference/lore-server-config.md#container-sockets)).
- One `lore.storage.v1` streaming call: `Get`, `GetResolved`, `Put`, `PutResolved` or `Copy`, from when it starts to when it ends, however it ends.

Replication between servers reaches the peer's internal QUIC endpoint, not these two protocols, so it forms no usage window and isn't counted ([Replicated store mode](../reference/lore-server-config.md#replicated-store-mode)).

```mermaid
sequenceDiagram
    participant C as Client
    participant S as Lore Server
    participant H as StorageUsage hook
    C->>S: Authorize (repository, user)
    Note over S: usage window starts
    C->>S: gets, puts and copies
    S-->>C: responses
    loop every report interval while the window is open
        S->>H: totals since the previous report
    end
    C->>S: Authorize stop, or close the connection
    Note over S: usage window ends
    S->>H: totals since the previous report
```

The context carries the usage window's repository, user, user agent and correlation ID, and a metadata entry naming the protocol the window came from: `lore-storage/0.4` for an authorization over QUIC or the Unix domain socket, `lore.storage.v1` for a gRPC streaming call. A usage window is a whole authorization on the first and a single call on the second, so a hook needs the protocol to compare window counts and event rates across them. The values name the protocols as clients select them, and change only with a new protocol. If a connection identifies itself more than once, a usage window takes the user agent the connection held when the window started.

**Totals.** A leaf fragment is one without the `PayloadFragmented` flag, so its payload is data rather than a list of other fragments ([Recursive fragmentation](../explanation/system-design.md#84-recursive-fragmentation)). A resolved get reads a fragment through a mutable key, and a resolved put stores a fragment and publishes a key naming it ([Two transports, one logical surface](../explanation/system-design.md#181-two-transports-one-logical-surface)). A usage window counts its successful operations only:

| Total | What it counts |
|---|---|
| Gets | Fragments served by a get or a resolved get |
| Get payload bytes | Payload size of each fragment served: the bytes the server sent the client |
| Get leaf content bytes | Content size of each leaf fragment served |
| Puts | Fragments stored by a put or a resolved put |
| Put payload bytes | Payload size of each put: the bytes the client sent |
| Put leaf content bytes | Content size of each leaf fragment put |
| Leaf puts | Leaf fragments put |
| Copies | Fragments copied |

Every put carries its payload, so payload bytes are what crossed the connection, compressed when the fragment is. Content bytes are the uncompressed size of the data. They count leaves only because a fragment list's content size spans all the content below it (`validate_fragment_list` in `lore-storage/src/immutable_store.rs`). Counting both would count a chunked file once for its list and again for its leaves.

A copy adds to no byte total, since the client sends no data. Leaf puts and leaf content bytes let an operator estimate the data copies made available. Gets that return only a fragment's metadata transfer no payload and count nothing.

**Firing.** A usage window reports to its hook once every report interval while it stays open, counted from when it started, and once more after it has ended and all operations in it have finished. Each report carries the totals counted since the window's previous report, so a hook sums the reports for a user and repository to get their totals. Lore Server sends no report that would count nothing. An operation counts in the first report after it finishes, so an operation still in flight when the authorization stops or the connection closes counts if it succeeds. Each operation adds to the usage window's totals once, when it finishes, and operations in one usage window don't wait on each other. When no hook is registered for `StorageUsage`, a usage window keeps no totals and dispatches nothing.

**Report interval.** A new server setting, `server.storage_usage_report_interval_seconds`, sets the report interval. It defaults to `3600`, one hour, and must be at least `1`: Lore Server refuses to start with `0`. It applies to every usage window and every `StorageUsage` hook on the server. A shorter interval lowers the reporting delay and the usage an abrupt stop loses, and raises the event rate in proportion.

### The command hook

The command hook runs an operator's program with the hook context rendered into its arguments. It accepts `Lock` and `StorageUsage` in an entry's hook points, and refuses at startup, with a configuration error, a `pre` entry that names either, since those points dispatch no pre-handler. A `{user_agent}` placeholder renders the user agent, and the new metadata entries render through `{metadata:<key>}` like the existing ones.

## Compatibility

- **Wire format** — N/A. No message, framing or serialization changes.
- **Client/server protocols** — No RPC or message changes, and clients see no difference. A request one server forwards to another gains an optional `on-behalf-of-user-agent` metadata header. A server running an earlier release ignores it, and a request from one arrives without it, which gives its hooks no user agent.
- **On-disk format** — N/A. Nothing is stored.
- **CLI and public API** — No `lore` subcommand, option, output or `lore-capi` change.
- **Lore Server hook API** — The `lore-server` crate's hook API, which out-of-tree hooks compile against, changes in two ways:
  - It gains the `Lock` and `StorageUsage` hook points, a user agent accessor on `HookContext` with its builder method, and named metadata keys for the push revisions, the lock count and caller, and the storage protocol and totals. Every existing accessor and metadata key, `revision()` included, keeps its meaning.
  - `HookPoint` isn't `#[non_exhaustive]` (`HookPoint` in `lore-server/src/hooks/traits.rs`), so a hook that matches on it exhaustively stops compiling until it adds the new arms. A hook whose `hook_points` returns `HookPoint::all()` starts receiving `Lock` and `StorageUsage` contexts, which carry no revision, and `StorageUsage` contexts carry no branch.
- **Server configuration** — A `[hooks.<name>]` table doesn't change, apart from the command hook accepting the new hook points and placeholder (*The command hook*). The `[server]` table gains `storage_usage_report_interval_seconds` (*Report interval*). A configuration without it reports every hour.

## Non-Functional Considerations

- **Concurrency** — Operations in a usage window update its totals without waiting on each other. Each count lands in exactly one report, so a window's reports add up to its totals, but an operation that finishes while a report is being taken may have its counts split across that report and the next.
- **Memory** — A usage window holds a fixed set of counters while a hook is registered for `StorageUsage`, and nothing otherwise. A `lore-storage/0.4` connection holds the client's user agent, at most 256 bytes. A lock hook's context holds a count, not the locked paths. Nothing grows with repository or file size.
- **Statelessness** — Storage totals live as long as their usage window and are gone once the hook has fired. Lore Server keeps no usage state across usage windows and persists none.
- **Determinism** — Preserved. Hooks observe operations and change none of their results.
- **Latency** — The server doesn't await a post-handler, so it doesn't delay the response, apart from the command hook's shared concurrency limit (*Risks and Assumptions*). Counting a storage operation adds a small, fixed amount of work when it finishes, and nothing when no `StorageUsage` hook is registered. Capturing the user agent copies at most 256 bytes once per `ClientIdentify`, once per gRPC request that has a hook registered for its hook point, and once per request at a hook point that a server forwards to a peer.
- **Delivery** — Each event reaches each registered hook at most once. A hook loses an event if it runs past the post-handler timeout, 30 seconds by default, or if the server stops before the hook finishes. An abrupt stop loses up to one report interval of each open usage window's usage: what it counted since its last report. Lore Server logs a post-handler that times out as an error, and an abrupt stop leaves no record of the usage windows it lost.
- **Ordering** — Events carry no ordering guarantee: each post-handler runs in its own task, so two events close together can reach a hook in either order.
- **Event volume** — A server fires at most one `StorageUsage` event per usage window, plus at most one for each report interval a window stays open. The event rate follows the rate at which clients open authorizations and streaming calls, and the number of long-lived ones, not the rate of fragments.

## Migration Plan

No client protocol or stored data changes, and the header forwarded requests gain is optional, so servers and clients of any version keep working together. The hook API changes in *Compatibility* can break out-of-tree hooks at build time. A hook whose `hook_points` returns `HookPoint::all()` builds unchanged but starts receiving `Lock` and `StorageUsage` contexts:

- **When a hook builds against the release.** A hook makes the changes *Compatibility* lists for the hook API. A hook that returns `HookPoint::all()` checks that its post-handlers accept contexts without a revision or branch, or returns the hook points it handled before.
- **Announcement.** The release notes name the changes, so an operator knows to check their hooks before upgrading.
- **Rollback.** An operator whose hooks fail to build against the release runs the previous release with the previous build of their hooks. Lore Server stores no usage state, so nothing needs restoring. The previous release refuses a command hook entry that names `Lock`, `StorageUsage` or `{user_agent}`, so an operator removes those entries before rolling back.

## Security Considerations

The user agent is client-controlled and unauthenticated: any client can send any value. Hooks receive it as the client's claim, not as an identity, and the user ID from the verified token remains what identifies the caller: the context's user, and at `Lock` the caller entry. Lore Server passes on only values within the limits above, so a hook that logs or passes on the value can't receive control characters or an unbounded string. Printable ASCII still allows a leading `-` and shell metacharacters, so a command hook entry that renders `{user_agent}` into a program's arguments is subject to the warnings on [client-controlled values](../reference/lore-server-config.md#client-controlled-values).

A client can't inflate another user's storage totals: a usage window counts only the operations of its own authorization or call, under the user and repository its authorization names. A client that opens many short usage windows makes many events. Each costs the server one spawned task per registered hook, and only when a `StorageUsage` hook is registered.

## Privacy Considerations

Hooks receive the user agent, which names the client application and its version. The client can include other information in it, such as a host or user name. Hooks already receive the user ID, the repository and, for pushes, the client's IP address. The storage totals say how much a user moved in a repository, not which fragments or paths. The lock hook says how many locks the server granted a user, not which, and names the user who asked for them.

Lore Server keeps none of this: it hands each context to the registered hooks and drops it. What is stored, where, and for how long is up to the operator's hooks, and so is honoring requests to delete it. A server with no hook registered for a point gives its own hooks none of this data. A server that forwards a request to a peer still sends the peer the client's user agent, for the peer's hooks. The command hook passes the values it renders as a program's arguments, which other users of the host can read in the process list.

## Risks and Assumptions

**Assumptions**

- **Assumption:** Current clients use `lore-storage/0.4` and `lore.storage.v1` for storage, so leaving `urc/0.2` and `urc.rpc` out loses little traffic. — *invalidated if:* a significant client population still uses an older storage protocol, which would leave its traffic unaccounted.
- **Assumption:** Clients send a user agent that identifies them well enough to tell applications apart. — *invalidated if:* most clients send a generic value, which would make G1 hold technically but tell an operator little.

**Risks**

- **Risk:** A hook's totals for a long-lived connection, such as a service client that stays connected for days, lag its traffic by up to one report interval, and an abrupt stop loses up to one report interval of usage (*Delivery*). — *mitigation:* the report interval bounds both. Its default of an hour keeps a connection that stays open for days to one event per hour, and an operator who needs fresher totals can shorten it.
- **Risk:** The command hook's `max_concurrent` limit is shared by its pre and post runs, so a `StorageUsage` or `Lock` post entry that runs often can hold slots a pre entry at another point waits for, and that pre entry refuses with `UNAVAILABLE` at its timeout. — *mitigation:* the limit applies only to the command hook, and only when a pre entry exists beside the new post entries. An operator sizes `max_concurrent` for both, or keeps a fast post program. A request with no pre entry is never delayed by a post run.
- **Risk:** A slow `StorageUsage` hook accumulates spawned tasks under high connection churn. — *mitigation:* the post-handler timeout bounds how long each task runs, not how many run at once. This proposal accepts that, as for the existing hook points' post-handlers.
- **Risk:** A Lore Server whose store reads from and writes to an upstream, such as a [machine server](2026-10-12-machine-level-lore-server-for-containers.md#machine-server-identity), reaches the upstream under its own identity. The upstream's `StorageUsage` hook attributes that traffic to the server, not to its users. — *mitigation:* the server's own `StorageUsage` hook counts its clients' traffic under their users. An operator who wants per-user totals registers the hook there too, and leaves those servers' identities out of the upstream's totals. A Lore Server names its product `lore-server` in its user agent by default, which helps find those identities, but only the identity is verified, so a client can't escape accounting by naming itself `lore-server`.

## Drawbacks

- A hook that matches on `HookPoint` exhaustively has to be changed and rebuilt to upgrade.

## Alternatives Considered

### Account for usage from metrics

Add user, repository and full user agent labels to the existing storage and push metrics, and derive usage from the metrics backend.

*Rejected because:* each label multiplies the number of series by the number of its values, so series would grow with users × repositories × client versions. Metrics backends also aggregate and expire samples, which suits dashboards but not per-user accounting.

### Fire a hook per storage operation

Dispatch a `StorageUsage` post-handler for every get, put and copy, carrying that operation's sizes.

*Rejected because:* a usage window holds one operation for every fragment the client transfers in it, so a sync or push of many files makes many operations. Each operation would spawn a task per registered hook, which adds cost to the hottest path in Lore Server, and every hook would have to aggregate the events itself.

### Report storage usage only when a usage window ends

Fire `StorageUsage` once per usage window, when it ends, with all its totals.

*Rejected because:* a service client's connection can stay open for days. A hook would see none of its traffic until the connection closed, and an abrupt server stop would lose all usage totals for that connection. Periodic reports limit both the reporting delay and the lost usage totals to one report interval, for one event per interval per open window.

### Read the resulting revision in the `BranchPush` response handler

The response handler's context already carries the branch latest after the push, so a hook could record the push there.

*Rejected because:* the response handler is synchronous and runs inline, to completion, before the response is sent (`HookDispatcher::dispatch_response` in `lore-server/src/hooks/dispatch.rs`). It can't await, and its timeout is checked only after it returns, so a hook that publishes events from it delays every push, which G5 rules out.

### Change `revision()` to the resulting revision

Make the post-handler's `revision()` the branch latest the push left, so it and `revision_number()` describe the same revision, and add only the previous latest.

*Rejected because:* it silently changes what existing post-handlers see after a fast-forward merge, and leaves no way to reach the revision the client sent, since a merge the client pushed also has a second parent. Separate fields keep `revision()` as it is and give a hook both.

### Build accounting on server notifications

Lore Server already publishes a [notification](../glossary.md#notification) when a branch is pushed, with the resulting revision, and when resources are locked, with the user (`BranchPushed` and `ResourceLocked` in `lore-proto/proto/lore_notification.proto`). A client subscribes to one repository's notifications with `lore notification subscribe`.

*Rejected because:* notifications carry no user agent and no storage traffic, and list the locked resources rather than how many locks were newly granted. An operator would also need a subscriber per repository running beside the hooks they already register.

### Mark `HookPoint` `#[non_exhaustive]`

Require a wildcard arm in every match on `HookPoint`, so a hook point added later doesn't break a hook's build.

*Rejected because:* hooks compile into the server against its exact source ([Hook system config](../reference/lore-server-config.md#hook-system-config)), so a new hook point requires one rebuild either way. For a hook that registers for every hook point, a build error tells the author that the hook now receives contexts without a revision or branch. A wildcard arm would accept those contexts silently.

### Put the user agent in context metadata

Pass the user agent as an entry in the hook context's string map, as the branch name is today.

*Rejected because:* every hook point needs it, unlike the values one hook point carries in metadata, and a typed field documents it, lets the compiler find every hook context that should carry it, and keeps hooks from depending on a key's spelling.

## Unresolved Questions

None.
