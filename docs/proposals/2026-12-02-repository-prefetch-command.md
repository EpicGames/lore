---
lep: 2026-12-02-repository-prefetch-command
title: Repository prefetch command
authors:
  - matthew.hoffman
status: Draft
created: 2026-12-02
updated: 2026-12-15
---

# Repository prefetch command

## Summary

Lore can fetch a revision's tree and file content into a local store ahead of demand, but only as a side effect of cloning a virtual instance. This proposal adds `lore repository prefetch`, which runs the same prefetch on its own and returns when it ends. The caller chooses three things. Where it runs: inside an instance, or outside one, against a remote URL and a shared store. Which revision it fetches: a named branch or revision, or the latest on the remote. How much it fetches: the paths an access recording names, or every file of the revision, with what its links mount. The command's exit code says whether the prefetch fetched everything or failed, and the command reports each item that failed.

## Motivation

A machine can't be prepared for clones and syncs it hasn't made yet. A build machine or a workstation that fetches a revision's content overnight could then clone or sync to that revision without downloading it again. Lore has no command that does the fetch on its own:

- **A prefetch starts only from a virtual clone.** A clone of a virtual instance starts a background prefetch once it has published, unless it is bare, the repository is empty, or there is nothing to fetch: by default it loads the revision's tree, and with `lore clone --prefetch <file>` it first fetches the paths an access recording names ([CLI reference](../reference/lore-cli-commands.md), `clone_materialize_hold` in `lore-revision/src/repository/clone.rs`). Nothing starts one on an existing instance, and nothing starts one without an instance.
- **A prefetch fetches only the revision the instance serves.** The task reads the provider's held revision and stops starting work once the provider serves another (`stop_when_superseded` in `lore-revision/src/fs/prefetch.rs`). A machine can't fetch the revision it will sync to next.
- **A script can't tell when a prefetch ends, or how.** The clone returns before the prefetch finishes, and the prefetch reports only summary lines in the service log, one for each part of its work. [Align the SWFS Provider with the FUSE Provider](2026-11-19-align-swfs-with-fuse.md) records this as a drawback and leaves a completion signal out of its scope.
- **A prefetch's failures are easy to miss.** A recording that can't be read is a warning, and the clone succeeds and fetches nothing from it (`read_recording` in `lore-revision/src/repository/prefetch.rs`). Fetches that fail are a count in the summary line (`lore-revision/src/fs/prefetch.rs`).

## Goals / Non-Goals

### Goals

1. **G1 — With or without an instance.** A prefetch runs inside a repository instance, into the store that instance uses, or outside one, against a remote URL, into a shared store.
2. **G2 — A chosen revision.** A prefetch targets a named branch or revision. With neither, it targets the latest revision of the branch on the remote, as a clone does.
3. **G3 — A file, or everything.** A prefetch takes an access recording, as `lore clone --prefetch` does, or an option that stands in for the file and fetches every file of the revision, with what its links mount.
4. **G4 — The command ends when the prefetch does.** The command returns when its prefetch ends, and its exit code tells a prefetch that fetched everything from one that failed. A prefetch that fetched everything doesn't mean the store still holds everything: a store too small for what the prefetch fetched evicts some of it (*Risks and Assumptions*).
5. **G5 — Errors are reported.** A prefetch that can't start fails the command. A running prefetch reports the paths that fail to its caller, one by one up to a limit and as a count past it, and the number of node blocks that fail.
6. **G6 — With or without the service.** The command works for a caller that uses the service and for one that doesn't, as other commands do.
7. **G7 — Repeated prefetches don't repeat downloads.** A prefetch doesn't download content its store already holds, and prefetches that run at the same time in one service fetch the content they have in common once.

### Non-Goals

- **Background prefetches.** The command doesn't return before its prefetch ends, and Lore gains no way to list, wait on or cancel a prefetch from another process. A caller that wants a prefetch in the background runs the command in the background.
- **Cancellation.** This proposal adds no way to stop a prefetch. A prefetch the service runs continues to its end when its caller leaves, as any command the service runs does: the service runs a command in a task of its own, and only logs a message it can't send to the client (`handle_connection` in `lore/src/remote/connection.rs`). [Cancellable API calls](2026-11-25-cancellable-api-calls.md) gives a caller a token that asks its calls to stop, and a command honors it only once it has been audited for it ([ADR-00058](../developing/decisions/00058-client-calls-stop-cooperatively-and-leave-what-a-crash-leaves.md)). The prefetch command doesn't honor it yet: a cancelled prefetch runs to its end and reports its normal outcome. Making it stop is follow-up work.
- **Managing a clone's prefetch.** A clone's prefetch still runs in the background, with no completion signal. A script that needs to know a clone's content is local runs the command in the instance after the clone.
- **Changes to the access recording.** This proposal doesn't change the recording's format or how a virtual instance records one. A line names one literal path, and may list node block indices after a tab (`parse_recording` in `lore-revision/src/repository/prefetch.rs`). The format has no wildcard, so G3's "everything" is an option of the command, not a pattern in a file.
- **Cloning or syncing to the prefetched revision by default.** A clone or sync after a prefetch names the revision the prefetch fetched. An option that picks the latest revision the store already holds is a separate proposal.
- **Protection from eviction.** The store evicts prefetched content like any other content the remote also holds ([configuration reference](../reference/lore-cli-config.md), `[store]`). The user sizes the store for what they prefetch (*Running a prefetch*).
- **A size check.** The command doesn't compare what a prefetch would fetch with the store's limits before it fetches. An option that refuses a prefetch larger than the store keeps is a separate proposal.
- **A view filter outside an instance.** Inside an instance a prefetch honors the instance's view filter, as a clone's does. The command takes no view filter of its own, so a prefetch outside an instance has none.
- **Fetching a list of fragments.** A prefetch names paths in a revision, not fragment addresses.
- **Changing `lore clone --prefetch`.** The option and what it does stay as they are, on every kind of clone. A clone still only warns about a recording it can't read, which Motivation names as easy to miss: this proposal fixes that for the command and leaves the clone as it is.
- **A recording's paths below a layer, outside an SWFS instance.** A layer isn't part of a revision's tree. `--all` in an instance enters the instance's layers, but a recording's path below a layer is fetched only where the prefetch resolves through an SWFS instance that serves the revision, as that instance's clone prefetch does today. Anywhere else the path is skipped as one the revision doesn't hold, so there the two modes differ: `--all` fetches a layer's files and a recording that names them doesn't. Making a recording enter layers everywhere is a separate concern.
- **Scheduling.** Running a prefetch daily, or on any timer, is left to the caller.

## Proposed Design

### What a prefetch is

A prefetch fetches, into one local store, part of one revision of one repository. What it fetches is given by an access recording, or by "everything":

- **A recording** names paths. The prefetch fetches a file's content and loads a directory's listing. It also loads the node blocks whose indices the recording's lines list.
- **Everything** is every file of the revision's tree, of the trees its links mount and, in an instance, of the trees the instance's layers mount. The prefetch fetches each file's content.

The prefetch also loads the revision's tree, as a virtual clone's prefetch does today. `LORE_TREE_PREFETCH_DEPTH` selects how much of it (`TreePrefetch` in `lore-revision/src/repository/prefetch.rs`):

- **Unset, or `blocks`** — every node block of the revision, with its name table and file-metadata block. This is the default. It loads the blocks from the revision's list of block addresses, so it doesn't walk the tree and the view filter doesn't narrow it.
- **`all`** — the whole tree the view filter keeps, walked from the root.
- **A number above zero** — the tree the view filter keeps, down to that many levels below the root.
- **`0`** — no tree, beyond what resolving the prefetch's paths reads.
- **Anything else** — the default, with a warning in the log.

The setting applies to a recording and to `--all` alike. Under `--all` it changes what the prefetch loads ahead of the walk, not which files it fetches: the walk reads every directory it enters whatever the setting. There `all` and a number load the blocks as `blocks` does, so that the tree is walked once. Lore reads the variable in the process that runs the prefetch, which is the service for a caller that uses it.

Inside an instance, a prefetch skips a path the instance's view filter excludes, as a clone's prefetch does. Outside an instance there is no view filter.

A clone's prefetch runs the same code with the clone's own values: its remote, store, revision and recording. It still starts after the clone publishes and runs in the background, and a hand-over or an unmount stops it as today: a hand-over lets the fetches in flight finish, and an unmount aborts them (`stop_when_superseded` and `PrefetchTasks::stop` in `lore-revision/src/fs/prefetch.rs`).

A prefetch needs no mount: a recorded path resolves against the revision's tree. The command's prefetch enters the links of the revision, for a recording and for `--all` alike, and fetches a linked file through the repository the link mounts. A link whose tree can't be loaded, as where the remote doesn't hold it or refuses the caller, is reported as the link, once, by the path it is mounted at: what the caller needs to know is that the link failed, and with it everything below. Under `--all` the link is one failed item. For a recording, the prefetch loads a link's tree once: the first recorded path to enter the link is reported as the link, with the cause, and each later path below it is counted as failed, without a report of its own and without loading the tree again. Under `--all`, a directory whose entries can't be read is a failed item too, in the revision's tree and in a linked one alike, and the prefetch goes on with the rest of the tree, as a recording's goes on past a path that fails. Under `--all` in an instance, the prefetch also enters the instance's layers as it enters links: each at its current revision, where the revision holds nothing at the layer's path, and a layer whose tree can't be loaded is a failed item. A prefetch by URL has no instance, so it has no layers to enter. A clone's prefetch differs, and doesn't change: its tree part doesn't enter links (`warm_tree` in `lore-revision/src/repository/clone.rs`), and in a FUSE instance its recording part skips what a link serves (*Drawbacks*). One case differs. A prefetch of the revision an SWFS instance serves, whether a clone or the command starts it, resolves a recording's paths and loads the tree through the provider, which is how a recording fetches what layers serve too. Under `--all`, the file content doesn't go through the provider: the prefetch walks the revision's tree, and the trees its links and the instance's layers mount, with no mount. A hand-over doesn't stop a prefetch the command runs, where it stops a clone's: the command's prefetch keeps the revision it started with and fetches the rest of it after the instance moves to another. An unmount of that instance aborts such a prefetch as it aborts a clone's, and the command then fails as cancelled (*Outcome*). Under `--all` that holds while the prefetch loads the tree; the walk that follows and fetches file content needs no mount, and an unmount doesn't stop it. The provider resolves only the revision it serves, so a prefetch of another revision in an SWFS instance needs no mount and, for a recording, skips the paths a layer serves, like any other (*Non-Goals*). A virtual instance's reads find what a prefetch fetched because both use the same store.

Content the store already holds isn't downloaded again. In one process, reads that miss the same content of one repository at the same time already share one fetch from the remote (`fetch_single_flight` for file content and `load_fragment` for node blocks, both in `lore-storage/src/read.rs`), so content that two prefetches in one service both name is downloaded once (G7). Two commands that don't use the service don't run at the same time on one store: the second waits for the first (*Non-Functional Considerations*).

### Running a prefetch

`lore repository prefetch` takes a recording, or `--all` in its place (G3), and returns when the prefetch ends (G4).

- **Inside an instance** (G1). The remote, the repository and the store are the instance's. The instance may be virtual or not.
- **Outside an instance** (G1). `--url <url>` takes the remote URL that `lore clone` takes. The store is the shared store a clone of that URL would use, or the one `--shared-store-path` names. Where that store doesn't exist, the command creates it as a clone would, once the remote has resolved the revision: a prefetch of a revision the remote doesn't hold creates no store. A store the command creates has the default limits, 10 GiB and 2,000,000 fragments ([configuration reference](../reference/lore-cli-config.md), `[store]`), and the command takes no option to change them. A user who needs other limits creates the store first, with `lore shared-store create <url> --max-size <bytes> --max-capacity <fragments>`, and the prefetch then uses it. A later clone or sync reads what the prefetch fetched only where it uses the same shared store: a virtual instance always does, and any other clone does with `--use-shared-store`, or on a machine set to use the shared store automatically (`lore shared-store set-use-automatically`).
- **Revision** (G2). `--branch <branch>` and `--revision <revision>` name the target as they do for `lore clone`. With neither, the target is the latest revision on the remote of the instance's current branch, or of the repository's default branch outside an instance. The command resolves the revision on the remote before it fetches, so a caller without access to the repository gets an error and no prefetch.

The command fails, and fetches nothing, when the recording can't be read or is larger than the limit a clone applies (128 MiB, `PREFETCH_FILE_LIMIT` in `lore-revision/src/repository/prefetch.rs`), when the revision doesn't resolve, or when the store can't be opened (G5).

The command runs where other commands run: in the service for a caller that uses it, and in the caller's process for one that doesn't (G6). The C API gains one call for it.

### Outcome

The command's exit code tells these apart (G4):

- **Complete.** The prefetch fetched into the store every path it named, apart from the paths it skipped, and flushed the store. A prefetch that skips paths is still complete. The store may have evicted some of that content since (*Risks and Assumptions*). A prefetch skips a path the revision doesn't hold, a path whose kind differs from the kind recorded, and a path the view filter excludes. A recording's prefetch through an SWFS instance also skips a path the working tree leaves absent. It counts the recorded paths it skips, and a skipped path isn't a failure.
- **Failed.** The prefetch ran to its end and at least one fetch failed, or it couldn't continue.
- **Cancelled.** The prefetch stopped before its end because the SWFS instance it resolves through unmounted, as where the instance is deleted or the service stops. The command fails with the existing `Cancelled` (33), and what the prefetch had fetched stays in the store. An unmount stops the part of a prefetch that goes through the mount: a recording's paths, and the tree load that `--all` starts with. The command ends there as cancelled, and under `--all` it fetches no file content. The fetch of every file's content under `--all` doesn't go through the mount: once it has begun, an unmount waits for it to end, and the command reports its normal outcome.

### Errors

A prefetch reports a path that fails to its caller as it fails, as an event with the path and the cause (G5), in the form storage operations report per-item failures ([ADR-00052](../developing/decisions/00052-storage-per-item-error-detail.md)). Every part of the prefetch sends its failed items to one task, which counts them and reports them. It reports the first 30 one by one, and the CLI prints each. When another fails, it reports once that more items are failing than it lists, and from then on only counts them: a prefetch whose every item fails would otherwise print a line for each. The summary carries the total. The limit is a constant in the code (`FAILURES_REPORTED_EACH` in `lore-revision/src/repository/prefetch/command.rs`), not an option. An item that fails for a cause an earlier item reported is counted and isn't reported by itself: a recorded path below a link whose tree failed to load, which the link's own report covers, and a file of a repository the prefetch can't connect to. Node blocks that fail to load aren't reported one by one: when the part that loads them ends, the prefetch reports them as one failed item that carries their count and no path. That item says a part of the prefetch failed. It doesn't say what the caller lost, since a caller can't tell which directories a node block holds. So under `--all`, the walk also reports each directory it can't list, by path, the directories of a node block that failed to load among them. The two aren't one failure reported twice: the first is the load that failed, the second is what it cost, and the total counts both. A fetch that fails doesn't stop the prefetch. The prefetch continues with the rest and ends as failed.

When it ends, the command reports one summary: what it fetched, skipped and failed to fetch. A prefetch that has reported its beginning always reports its end, with that summary and whether it is complete, where it failed or was cancelled part-way too. The summary of a prefetch that stops part-way counts every item that had failed when it stopped. A prefetch that can't start, as where its recording can't be read or its revision doesn't resolve, reports neither, and the command's result carries the error.

## Compatibility

- **Wire format** — The remote's wire format doesn't change. The service and client exchange commands and events over local IPC, and this proposal adds one command and five events to that encoding ([ADR-00022](../developing/decisions/00022-service-ipc-bitcode.md)). That changes the schema the two compare when they connect, so a client and a service from either side of the change refuse each other on every relayed call, not only a prefetch, and the client's command fails with `ServiceUnavailable` ([ADR-00025](../developing/decisions/00025-service-version-compatibility.md)). *Migration Plan* gives the step that replaces the service.
- **Client/server protocols** — N/A for the remote protocol: no new RPCs. A prefetch makes the requests a clone's prefetch makes, and makes them for each repository a link mounts as well, on the same remote.
- **On-disk format** — N/A. A prefetch stores ordinary fragments, and no record of a prefetch is written.
- **CLI and public API** —
  - New `lore repository prefetch`.
  - Exit codes, from `lore-base/src/error.rs`:
    - 0 for a complete prefetch.
    - For a failed one, the code of its highest-severity failed item, ranked as storage commands rank theirs ([ADR-00052](../developing/decisions/00052-storage-per-item-error-detail.md)): a failure the caller can fix, then a failure of the store or the remote, then a request to retry, then a lookup that missed.
    - For a prefetch that can't start, such as one whose recording can't be read, whose revision doesn't resolve or whose remote can't be reached, and for one that an error other than an item's stops, the code of that error.
    - The existing `Cancelled` (33) for a prefetch that an unmount stopped before its end.
    - A call made with the global `--no-block` exits with the existing `WouldBlock` (55) where another process holds the store. Today the option covers opening an instance (`opens_without_waiting` in `lore/src/call.rs`). This proposal extends it to the store a prefetch opens outside an instance.
  - New `lore-capi` call `lore_repository_prefetch`, with an `_async` form.
  - New events `RepositoryPrefetchBegin`, `RepositoryPrefetchProgress`, `RepositoryPrefetchItemFailed` for a failed item, `RepositoryPrefetchManyFailed`, sent once when more items have failed than are reported one by one, and `RepositoryPrefetchEnd`, which carries the outcome and the counts and follows every `RepositoryPrefetchBegin`. The events are appended to the event list and are no larger than the largest existing event, so `lore_event_t` keeps its size, and the existing event tags keep their values. The additions break no caller built against an earlier `lore.h`.
  - `lore clone --prefetch <file>` doesn't change.
- **Environment** — `LORE_TREE_PREFETCH_DEPTH` applies to a prefetch the command runs, as it does to a clone's. Through the service, the service's environment sets it, not the caller's.
- **Glossary** — The *Prefetch* entry, which today describes fetching a listed set of files while cloning, widens to fetching a revision's tree and file content into a local store ahead of demand, from a clone or from the command. The glossary gains an *Access recording* entry.

## Non-Functional Considerations

- **Concurrency** — A prefetch runs beside reads, commands and other prefetches on the same store. Its fetches run under the limits a clone's prefetch has today: 2048 recorded paths resolving and 512 content fetches in flight (`RECORDING_RESOLVING` and `RECORDING_CONTENT_FETCHES` in `lore-revision/src/fs/prefetch.rs`).
  - **Store locks.** A prefetch is one use of its store, in the sense of [ADR-00024](../developing/decisions/00024-store-locks-held-per-span-contain-the-repository-lock.md): the process that runs it holds the store's locks from its start until it ends and its fetches are flushed. A store's lock excludes other processes, not other work in the same process.
  - **In the service.** The service shares one hold among everything it runs on a store, so commands the service carries out, its mounts and other prefetches run beside a prefetch. Where the service already has a virtual instance mounted on the store, it holds the locks for as long as the mount lasts, and a prefetch adds nothing. Where it doesn't, the prefetch makes the service hold them for as long as the prefetch runs, and a process that uses the store without the service waits until the prefetch ends.
  - **Without the service.** The command holds the store's locks in the caller's process until it returns, and every other process that uses the store waits for it. Where a service has a virtual instance mounted on the store, the command waits for that mount to end, or fails at once with the global `--no-block`. A caller for whom these waits matter should run the command through the service.
  - **Repository lock.** A prefetch takes no repository lock, in an instance or outside one. It writes only content to the store.
- **Memory** — A prefetch bounds what it resolves and fetches at once, as today. A recording is read whole, up to the existing limit (*Running a prefetch*).
- **Statelessness** — Preserved. A prefetch lives for one call and keeps no state after it.
- **Observability** — The command reports through its events: begin, progress, the first failed items one by one, that more are failing, and the outcome with its counts. A prefetch writes its log lines to the context it runs for. The command waits for its prefetch, so its lines go to the command's caller, in an SWFS instance too, where the prefetch reads through the mount. A clone's prefetch runs in the background after the clone has returned, so its summary lines go to the mount's log, or the service's, as today.
- **Determinism** — A prefetch changes only what is local. The same revision, with the same recording or with `--all`, selects the same content, apart from three inputs the revision doesn't record: the instance's view filter, which excludes paths; through an SWFS instance, the paths its working tree leaves absent as each recorded path resolves; and under `--all` in an instance, the instance's layers, each entered at its current revision.
- **Latency** — A prefetch competes with on-demand reads for the connection to the remote, as a clone's prefetch does today. A demand read's request carries priority, and a cap of 512 holds the background requests in flight on one connection so they don't queue ahead of it (`CACHE_GETS` in `lore-revision/src/immutable.rs`).

## Migration Plan

No stored data changes. A service started from an earlier build refuses clients of this one, and the reverse (*Compatibility*, Wire format), as after any change to the service's commands or events: stop the running service with `lore service stop` after upgrading, so that the new build's service starts in its place.

## Security Considerations

- **Access.** A prefetch runs with the caller's identity and resolves its revision on the remote before it fetches, so it fetches only what the caller may read. It reads each repository a link mounts with the same identity, on the same remote: a link the remote refuses the caller is a failed item, and its content isn't fetched. Through the service it uses the credentials a relayed command uses today: the client sends its global arguments, with any identity and access token they carry, along with the command, and the service runs the command with them (`MessageToServer` in `lore/src/remote/message.rs`).
- **A crafted recording.** A recording names paths and block indices only, and the existing size limit bounds what parsing one costs.
- **The process that reads the recording.** For a caller that uses the service, the service process opens the recording at the path the caller names, and creates the shared store at the path `--shared-store-path` names, with the service's own file access. A failed item's event returns the recorded path to the caller. `lore clone --prefetch` has the service read a recording the same way today.
- **Store contents.** Prefetched content is readable by every process that can read the store, as content a clone caches is.

## Privacy Considerations

A prefetch sends the remote the same requests a clone or a read of the same content would, so the remote learns nothing new in kind. That includes the requests for each repository a link mounts, which a read below the link would make. The remote does learn that a machine fetched a revision no instance on it has synced to. The recording is read locally and sent nowhere. Failed paths go to the caller only.

## Risks and Assumptions

**Assumptions**

- **Assumption:** A recorded path can be resolved against a revision's tree without a mount, with the result a FUSE instance's prefetch gets today for a path no link serves. — *invalidated if:* the FUSE provider resolves a path outside a link in a way the tree alone can't reproduce, so the clone path can't share the command's prefetch.
- **Assumption:** A later clone or sync that uses the shared store completes without downloading again the content the store holds. — *invalidated if:* a clone or sync downloads content its shared store already holds.
- **Assumption:** A caller that wants a prefetch in the background can run the command in the background and wait on that process itself. — *invalidated if:* callers need to see a prefetch from a process that didn't start it, or to stop one, which needs the service to keep a record of prefetches (*Alternatives Considered*).

**Risks**

- **Risk:** Eviction removes prefetched content before a clone or sync uses it, and that command downloads it again. A prefetch larger than its store's limits loses content this way while it runs, and still ends complete: complete means every fetch succeeded, not that the store still holds all of it. — *mitigation:* the user sizes the store, creating it with the limits the prefetch needs before a prefetch by URL (*Running a prefetch*), and the documentation for the command says how to size it. A check of a prefetch against the store's limits is left to a later proposal (*Non-Goals*).

## Drawbacks

- **A prefetch outside the service blocks its store for as long as it runs**, which can be hours, and itself waits on a store a service has mounted; a caller for whom that matters should run the command through the service (*Non-Functional Considerations*).
- A caller has no way to stop a prefetch the service runs. An unmount stops only the part that goes through an SWFS mount, and deleting the instance or stopping the service waits for an `--all` prefetch's fetch of file content.
- A script that needs a completion signal for a clone's content runs a second command after the clone.
- **One recording fetches less from a FUSE clone than from the command.** The command and an SWFS clone's prefetch fetch a recorded file a link serves, and a FUSE clone's prefetch skips it: that prefetch resolves a recorded path through directory listings built from the instance's own tree, where a link lists nothing (`Listing::build` in `lore-revision/src/fs/fuse/listing.rs`). The command's prefetch is the more complete one, and this proposal leaves a FUSE clone's as it is (*Non-Goals*). Bringing it to parity is follow-up work.

## Alternatives Considered

### Background prefetches the service manages

`lore repository prefetch start` returns an identifier once the service has started the prefetch, and `list`, `wait` and `cancel` act on running prefetches by identifier, a clone's included.

*Rejected because:* it needs an identifier for each prefetch, a record of running and ended prefetches in the service, four relay commands, and a second place for failures to go when no caller is waiting. A caller gets a background prefetch and its outcome from the command by running it in the background and waiting on that process. Stopping one waits on the command honoring a cancel (*Non-Goals*). The managed form can be added later over the same prefetch.

### A store command: `lore shared-store prefetch`

The command belongs to the shared store, names a store by path or URL, and has no instance form.

*Rejected because:* a prefetch names a repository, a revision and paths in it, and inside an instance it takes that instance's store, including a store that isn't shared. Under `lore repository`, one command covers both forms.

### Replace `lore clone --prefetch` with the command

Clone drops the option, and a user runs the command after the clone.

*Rejected because:* the option is in use, the clone already has every value the prefetch needs, and removing it is a breaking change that buys nothing once the clone and the command share one prefetch.

### Release the store's locks between batches

A prefetch holds the store's locks for one batch of fetches at a time, so other processes get the store between batches.

*Rejected because:* a store closes its packfiles each time its lock is released, and a store that doesn't keep its state between uses reloads at the next use ([ADR-00024](../developing/decisions/00024-store-locks-held-per-span-contain-the-repository-lock.md), *Consequences*). A prefetch would pay that for every batch. A mounted virtual instance already holds the locks for as long as it is mounted, so the release would help only on a store with no mount.

### Make a clone's or a sync's prefetch wait

`lore clone --prefetch <file>` gains an option that makes the clone return only when its prefetch ends, and `lore sync` gains both the prefetch option and the wait. No new command is added.

*Deferred because:* it reaches neither a revision the instance doesn't serve nor a machine with no instance (G1, G2), and it is the more complicated change: a clone and a sync would each need the completion signal, the failure reporting and the exit codes this proposal gives one command, on top of their own outcomes. Both options can be added later over the same prefetch.

### Keep prefetched content from eviction

The store keeps prefetched content from eviction until the caller releases it.

*Rejected because:* it needs a new kind of content in the store, with an on-disk record and a way to release it, where sizing the store gives the same result with none.

## Prior Art

- **Git's maintenance** has a `prefetch` task that fetches objects from a repository's remotes into hidden refs and leaves the branches a user sees alone, so a later `git fetch` has little to download ([git-maintenance](https://git-scm.com/docs/git-maintenance)). This proposal borrows that split: a prefetch fills the store and moves no instance to the revision. It leaves out the schedule that task runs on (*Non-Goals*).
- **VFS for Git** has a `prefetch` verb that downloads objects ahead of demand for a virtualized working tree ([microsoft/VFSForGit](https://github.com/microsoft/VFSForGit)). This proposal borrows a prefetch as a command of its own, separate from the clone.
- **Git** fetches the blobs a partial clone left out with `git backfill`, in batches ([git-backfill](https://git-scm.com/docs/git-backfill)). It fetches into an existing working repository only, which this proposal's URL form avoids.
- **Perforce** fills a proxy's cache without writing workspace files with `p4 -Z proxyload sync` ([P4 Proxy](https://help.perforce.com/helix-core/server-apps/p4sag/current/Content/P4SAG/chapter.proxy.html)). It is the closest match to a prefetch outside an instance.

## Unresolved Questions

None.
