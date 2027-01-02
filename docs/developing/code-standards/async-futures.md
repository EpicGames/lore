# Lore async future standards

This document defines how to write futures, boxes, and spawned tasks so that future sizes, poll frames, and heap allocations stay bounded.

## Overview

A future is stored as an enum of its suspension states. Its size is its largest state plus a prefix reserved in every state.

| Held in the prefix | Cause |
| --- | --- |
| The arguments of an `async fn` | Captured for the future's whole life. An argument used after an await is stored a second time, in the local it is moved into. |
| The captures of an `async move` block | Captured for the future's whole life, once. |
| A local live across two or more awaits | Reserved in every state, including states before it exists. |

| Held in a state after its last use | Cause |
| --- | --- |
| A value a pattern moves part of | `while let`, `for`, `if let`, `match`, and `select!` arms keep the scrutinee until its scope ends. |
| A borrowed local, or a local of a `Copy` type | Kept until its scope ends. |
| A shadowed local | Shadowing does not end storage. |
| The futures of `join!` | Held side by side: the sum, not the maximum. |

A future awaited inline is part of its parent's state, so a byte a callee holds is held by every future above it.

## 1. Allocation

- Don't add a heap allocation to reduce a future or a frame on a path that runs per item: per fragment, file, node, request, or connection. Reduce what the future holds. Once per client command or C API call isn't per item.
- Box only a cold path: a cache miss, an error or recovery path, a rarely taken branch. State in the function's doc comment that the path is cold.
- Remove a box whose future fits in its parent's largest state. The box costs an allocation and saves nothing.
- Use `async fn`, or `fn` returning `impl Future`, in a trait that is never used as `dyn`. `#[async_trait]` boxes every call.
- In `lore-revision` and `lore`, don't implement a method that a trait of the same crate declares `async fn` or with `impl` in its return type: one such impl method has rustc 1.100 borrow-check every async fn of the crate on one thread before its parallel borrow check ([ADR-00076](../decisions/00076-an-impl-of-a-crates-own-trait-implements-no-method-returning-impl-trait.md)). A provided method no impl overrides, an impl of another crate's trait, and code only `test-util` builds compile are allowed. Where only a dispatching enum calls the impls, make the methods inherent. Where code is generic over the trait, name each future as an associated type: a named future where the impl has one, such as a ready future that holds nothing, and otherwise pass the impl's `async fn` as a value, through a helper trait with an associated future type and a blanket impl over `Fn` types, as `find::ReadWalkMetadata` does. Don't replace such a trait with an enum, or with provided methods that branch on a constant, where an impl's future is on a per-item or per-request path: either makes every impl's future as large as the largest. `scripts/check-local-trait-futures.py`, a pre-commit hook, fails a change that adds such a method.
- Implement a trait declared with `#[async_trait]` with `#[lore_macro::async_trait_impl]` in place of `#[async_trait]`, where the impl is for a type of its own crate, has no generic parameters and isn't a test double ([ADR-00074](../decisions/00074-an-async-trait-impl-proves-its-futures-send-under-no-where-clauses.md)). It proves each method's future `Send` in an inherent function with no where-clauses, where the compiler shares the proof with every other such function, rather than under the method's where-clauses, where it proves the whole future again. A call allocates one box either way. Write a trait's default `async fn` whose future is large in the form `#[async_trait]` gives it, returning a box made in such a function.
- Spawn or box a large future in a function with no type parameters and no where-clauses, and leave `+ Send` off an `impl Future` that a generic function returns, so the proof is made where it is shared.
- Await another crate's high-level operation, one expected to take 10 ms or more, through a plain, non-generic form in the crate that defines it, so its future is compiled once, there, in a build with debug assertions ([ADR-00072](../decisions/00072-a-crate-awaits-another-crates-operation-through-a-boxed-or-stacked-form.md)). Write the form once, as a function whose body builds the operation's future and that returns `impl Future<Output = T>`, with `#[lore_macro::boxed_in_debug]` or `#[lore_macro::stacked_in_debug]`. Where debug assertions are off, as in `release`, the shipped build, the function is as written and its callers compile the future again, as they would awaiting the operation itself. Where the caller awaits the operation once per client command or C API call and boxes it to keep its own future small in the builds with debug assertions, the form is `*_boxed_in_debug`, which with debug assertions returns the future boxed; without them the caller holds the future inline, as awaiting the operation directly does. Where the caller boxes the future as a cold path, the form is `*_boxed`, which boxes it in every build, as do the `*_boxed` forms written before the switch. Otherwise, per command, per item or per request alike, the form is `*_stacked_in_debug`, which with debug assertions is an `#[inline(never)]` function that returns `lore_base::stack_future::StackFuture`, built with `StackFuture::new`, whose buffer is `returned_size` of the function whose future it stores, that future's exact size on every build. Make it `extern "C"` where that removes a copy at its callers in the `dev` disassembly; the version without debug assertions has no ABI. A caller that awaits a `*_stacked_in_debug` form in its own state copies the future there once, in a build with debug assertions. An operation generic over its caller's future or closure takes them in its stacked form as `Pin<&mut (dyn Future<Output = ()> + Send)>`, `&mut (dyn FnMut(..) + Send)` and `fn` pointers, as `move_root_stacked_in_debug` does, in both versions.
- Compile the body of a public async function that other crates await, and that is too large for LLVM to inline at an ordinary call, only in its own crate: mark a non-generic `pub async fn` with `#[cfg_attr(debug_assertions, inline(never))]` ([ADR-00081](../decisions/00081-a-crate-compiles-the-body-of-its-public-async-functions-once.md)). On a method, a generic function or a `fn` that returns an `async move` block, the attribute leaves the body compiled in every caller. Such a function returns, without awaiting it, the future of a marked `pub async fn` nested in it or in a private module, which takes the receiver as `this`. Where it runs per item and takes an argument larger than a pointer by value that it uses after an await, and holding that argument once makes its future smaller, it returns an `async move` block that owns its arguments and lends them to the marked body: each by `&`, or by `&mut` for what the body takes out, or, where they are many and no other code calls the body, all as one struct by one reference. The block awaits the body's future without pinning it in place: with debug assertions the marked body's constructor isn't inlined, so the await can copy the future into the block, a copy `release` doesn't make. Leave unmarked a function small enough to be inlined, one that only forwards to another future, and a generic one whose body can't be separated. Where debug assertions are off, as in `release`, the body is compiled in its callers.
- Build large shared data in its allocation with `Arc::new_uninit` and a write per field, as `State::new_shared` does. `Arc::new(value)` can build `value` on the stack and copy it.

```rust
/// Only the load is boxed, as in [`Self::block`]. Inline, it would make every future awaiting
/// a lookup as large as the load's, whether or not that lookup loads.
pub async fn block_file_metadata(
    &self,
    repository: Arc<RepositoryContext>,
    block_index: usize,
) -> Result<Arc<NodeFileMetadataBlock>, StateError> {
    {
        let lock = self.runtime.read();
        if lock.block_file_metadata.len() > block_index
            && let Some(block) = lock.block_file_metadata[block_index].upgrade()
        {
            return Ok(block);
        }
    }

    Box::pin(self.block_file_metadata_load(repository, block_index)).await
}
```

```rust
pub fn get(&self, address: &Address) -> impl Future<Output = Result<(Fragment, Bytes), ProtocolError>> {
    /// The body of [`StorageSession::get`].
    #[cfg_attr(debug_assertions, inline(never))]
    pub async fn get(this: &StorageSession, address: &Address) -> Result<(Fragment, Bytes), ProtocolError> {
        let (storage, session_id) = this.ensure().await?;
        storage.get(session_id, address).await
    }
    get(self, address)
}

pub fn put(
    &self,
    address: Address,
    fragment: Fragment,
    mut payload: Option<Bytes>,
) -> impl Future<Output = Result<(), ProtocolError>> {
    /// The body of [`StorageSession::put`], which takes `payload` out where it sends it.
    #[cfg_attr(debug_assertions, inline(never))]
    pub async fn put(
        this: &StorageSession,
        address: &Address,
        fragment: &Fragment,
        payload: &mut Option<Bytes>,
    ) -> Result<(), ProtocolError> {
        let (storage, session_id) = this.ensure().await?;
        storage
            .put(session_id, *address, *fragment, payload.take())
            .await
    }
    async move { put(self, &address, &fragment, &mut payload).await }
}
```

## 2. Arguments

- Write a function whose future is paid per item or sets the size of a command's future, and that keeps an argument larger than a pointer across an await, as a `fn` returning an `async move` block that uses its captures in place. Rebinding a capture stores it twice. Add `#[allow(clippy::manual_async_fn)]` and the doc line "Not an `async fn`, which would hold a second copy of its arguments."
- Return the inner future from a function that only forwards, rather than awaiting it.
- Pass data the caller keeps by reference.
- Take a value apart before building the future when the future uses only some of its fields.
- Capture every guard argument of a hand-written future in its block. An uncaptured argument is dropped when the function returns, not when the future completes.

```rust
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn emit_diff_item_with_auto_resolve(
    mut item: DiffItem,
    auto_resolve: bool,
    tx: &mpsc::Sender<Result<DiffItem, BranchError>>,
) -> impl Future<Output = Result<(), BranchError>> + '_ {
    async move {
        if auto_resolve
            && let DiffItem::Conflict(pair) = &item
            && let Some(resolved) = Box::pin(try_auto_resolve_conflict(&pair.0, &pair.1)).await?
        {
            item = DiffItem::Change(resolved);
        }
        let permit = tx
            .reserve()
            .await
            .map_err(|_closed| Internal::msg("diff3 channel closed"))?;
        permit.send(Ok(item));
        Ok(())
    }
}
```

## 3. Locals across awaits

- End a local's scope before the next await when it is not used after it.
- Keep the fields read from a large `Copy` value, not a copy of the value.
- Move a phase whose locals cross two of its awaits into a function of its own, so its locals are not reserved during the other phases.

```rust
// Holds the 32-byte hash across the read, not the 288-byte `Tree`.
let hash_node = state.tree(repository.clone()).await?.hash_node;
```

## 4. Loops, matches, and `select!`

- Take items with `let`-`else` in a `loop` when the body awaits. A `while let` scrutinee stays reserved beside the binding.
- Iterate by reference when the body awaits.
- Reduce an item to what the loop needs before the next await.
- Return the received value from a `select!` and await after it. Await a producer that outlives its channel outside the `select!`.
- Match an awaited `Result` directly, not a named local that `if let Ok(value) = local` moves out of.

```rust
// Holds the scrutinee and `change` across the report.
while let Some(change) = changes.next().await {
    report_scan_change(operation, repository, summary, &change).await?;
}

// Holds `change` alone.
loop {
    let Some(change) = changes.next().await else {
        break;
    };
    report_scan_change(operation, repository, summary, &change).await?;
}
```

## 5. Pinning, dispatch, and stack frames

- Do not pin a future captured by an `async move` block or passed to an `async fn`. `pin!` moves it into a local, so it is held twice. Pin it in the caller and pass `Pin<&mut impl Future>`, or build it inside the block.
- Dispatch over many variants by pinning each variant's future in a non-inlined frame of its own and awaiting it as `Pin<&mut dyn Future>`. An enum future is as large as its largest variant.
- Take a large value by reference. Passing it by value copies it onto the stack.
- Mark `#[inline]` a plain `fn` that does work before returning a large future. Called from another codegen unit without inlining, it makes its caller build the future in a stack temporary and copy it.
- Build a large future that a per-item path awaits in place, in the awaiting future's state: bind the call with `let`, and shadow the binding at once, in the same block, with `unsafe { Pin::new_unchecked(&mut future) }`, as `commit_file` does with its file write. `pin!(call())` builds the future in a stack temporary and copies it into the awaiting future's state. `tokio::pin!` and `call().await` also take it by value; their copies weren't measured. Have the callee return the future itself: a combinator such as `map` around it copies it once more, in whole or in part, when the combinator is built. A size test can't see the copy. Pin in place only where a count of the copies against the base shows it, and keep the safety argument of [ADR-00073](../decisions/00073-pin-a-large-per-item-future-in-place-where-pin-copies-it.md) in a `// SAFETY:` comment at the site. The ADR describes the count.

```rust
#[inline(never)]
pub(crate) fn run_handler<F: Future<Output = i32>>(
    command: LoreCommand,
    start: impl FnOnce(LoreCommand) -> F,
) -> i32 {
    block_on_command(pin!(start(command)))
}
```

## 6. Channels

- Reserve the slot, then build the item in the permit's `send` call. The future of `send(item)` holds the item while it waits.

```rust
let Ok(permit) = clone.file_tx.reserve().await else {
    return Err(CloneError::internal("Recursion task failed"));
};
permit.send(CloneWorkItem {
    repository: dispatcher.repository.clone(),
    node,
    repository_path: node_path,
});
```

## 7. Spawning

- Spawn the callee's future itself, not a block that awaits it. The block holds the moved arguments beside the callee's future for the task's life. Move permits and counters into the callee.
- Poll a future that needs bookkeeping through a pin-projected wrapper. A block that captures and awaits it holds it twice.
- Spawn per bounded unit of work. Each spawn allocates a task as large as its future.

```rust
lore_spawn!(tasks, count_worker(shared));
```

## 8. Recursion

- Walk a tree with an explicit worklist and await the per-directory future inline in the loop. A recursive `Box::pin` allocates per level, and stack use grows with depth.

## 9. Cancellation

A server request is cancelled cooperatively. Its handler is not dropped: the request is cancelled when the client goes away or the handler timeout elapses, and the work stops at its next check. The cancellation is carried on the execution context, so every task spawned with `lore_spawn!` inherits it, except work spawned under `outliving_request`.

- Assume a future is dropped at any await all the same. A server shutting down and client code still drop futures. Give work on another thread only memory that work owns, or memory whose release waits for that work. A buffer made by extending a borrow's lifetime, such as `Bytes::from_static` over a borrowed slice, is neither.
- Check with `lore_base::cancellation::check_cancelled()`, which `lore_revision::runtime` re-exports, or with `check_request_cancelled()` in a `lore-server` handler. A check reads the call's count of `no_cancel` guards, an atomic flag for the call and one for each cancellation it is a child of, and takes no lock.
- Check at the start of every loop whose iteration count grows with the repository, its history, or client input, and before each phase of a long operation.
- Check only where returning leaves no partial write: before an operation's first write, or between steps of read-only work. Never check after a write that later steps must follow up, such as storing a branch's latest revision, which a notification reports. Code that runs after such a write must not reach a check, including code in tasks it spawns. Spawn follow-up work that may outlive the response, such as post-handler hooks, under `lore_server::util::core_hop::outliving_request`, which runs it without the request's cancellation.
- Never check inside a single store read or write.
- At a check, stop spawning and drain the tasks in flight. Do not abort them: an aborted task drops a store operation part way.
- Check again before returning from a function that swallows its tasks' errors, so a cancelled call returns an error rather than an incomplete result its caller acts on.
- Return `Cancelled` as a declared variant of the error set. A set that receives it through `forward_any` declares the variant too, or it becomes `Internal`. Map it to `CANCELLED` in the handler with `filter_cancelled()` before any other mapping.

```rust
for to_named_node in to.children {
    if check_cancelled().is_err() {
        break;
    }
    // ... spawn the child's walk into `tasks` ...
}
while let Some(result) = tasks.join_next().await {
    // ... collect, keeping the first failure ...
}
// The children swallow some of their errors, so a list gathered while cancelled may be short.
check_cancelled()?;
```

### Client calls

A C API call is cancelled the same way, through the token its caller passes
([ADR-00058](../decisions/00058-client-calls-stop-cooperatively-and-leave-what-a-crash-leaves.md)).
A cancelled call leaves on disk and on the remote what terminating the process at that point leaves,
and leaves the library usable: every later call in the process behaves as in a new process started
on the same disk. The rules above apply, with these:

- A command honors a cancel only once it is armed: its wrapper runs it with the call's cancellation
  on its execution context. Until then the checks in the code it shares do nothing for it.
- A command with a part-way outcome may also check between two items of the working tree, between
  two entries of a batch, and between two requests to the remote, where the records the library
  keeps (the anchor, the stores, the staged changes, lock records) are consistent at that point.
  Never between records that belong together.
- Mark a stretch that must run to its end, such as the records that make a command's result
  official, with `lore_base::cancellation::no_cancel()`. While the guard lives, every check of
  the call made after it is taken, in shared code and in the tasks spawned under it included,
  reports not cancelled, and every wait for the cancellation goes on waiting. Spawn the tasks of
  the stretch under the guard. The guard applies to the call's own
  cancellation, not to a cancellation made as its child. State in the command's documentation
  what bounds the stretch.
- Honor a cancel where the call waits for a lock another call or process holds, with
  `lore_base::cancellation::unless_cancelled(wait)`, not with a check before the wait: a cancel
  that arrives after the check would go unseen until the lock is taken. Wrap only a wait that
  holds nothing part way, which dropping it at the cancel leaves as if it had never started.
  Honor it the same way where the call waits for a connection to the remote that the library's
  own work establishes, which runs to its end and leaves the connection to a later call.
- Check in every stage: in a producer and in each of its consumers. A consumer that does no reads
  or waits of its own needs no check: its producer's check and the bound of the stream between
  them bound it.
- Never check between sending a request that changes the remote and recording its answer.
- At a swallow site, a place that turns an error into a value or a branch (`.ok()`, `is_err()`,
  `unwrap_or_default`, `let _ =`), either `Cancelled` cannot arrive, or the site lets it through. A
  site whose branch starts further work is fixed before the command is armed.
- A command stops one of its own tasks outright only where the task only reads. A task that can
  have a file operation, a store write or a request to the remote in flight is drained. The site
  says why in its documentation and has a test.
- Spawn work that belongs to the process and not to the call, such as a connection's refresher or
  a delayed flush, outside the call's context. A call completes only once every task spawned under
  it has ended, so such a task would hold the call's `LORE_EVENT_COMPLETE` back.

The change that arms a command audits it against the code it is based on, every path and every
task it spawns included, and answers:

1. What does it load or change in memory, and does that agree with disk at each check?
2. Which records does it write, in what order, which belong together, and where are its tails?
3. Is what is on disk at each check a state the next call handles, and one a process that dies
   there can leave?
4. Is everything it holds (write access, locks, exclusive access to a store, permits, a virtual
   filesystem operation, lent buffers) given back on the cancelled path?
5. Does it wait for every task, file operation and request it has in flight?
6. Does it send the per-item and batch terminal events, cleanup and flushes it owes?
7. Is a call that shares its work (a write or read of one address, a connection, a limiter)
   unaffected?
8. At each swallow site on its path, can `Cancelled` arrive, and what happens to it?
9. Where does it stop a task outright today, what can be in flight then, and is that safe?
10. After a stop at each check, is everything it leaves in the process usable by the next call?

The answers give the command's consistency statement, what holds when it returns cancelled, which
its documentation and its reference in `lore.h` state, and from which its tests are derived. A
check goes only where the statement holds.

## 10. Measurement and tests

- Measure every change to async code against its base with `scripts/type-sizes.py`, and report the changed sizes in the commit message. Build the base and the change in the same working tree. `build` builds every workspace crate on `dev` and records each future's states. It compiles only the crates a change reaches; `rebuild` compiles them all. `compare` lists the futures whose size changed, and `show` prints what each state of a future holds.

  ```sh
  python3 scripts/type-sizes.py build base     # on the base revision
  python3 scripts/type-sizes.py build change   # on the change
  python3 scripts/type-sizes.py compare base change
  python3 scripts/type-sizes.py show change '<regex>'
  ```

- For a change that adds or removes a box, count the allocations of each affected command against the base with `scripts/allocations/compare.py`, and report them in the commit message. The script runs on Linux. Each `build` that makes the `lore` binary leaves it in `target/type-sizes/<label>-lore`. `--cwd` names the repository to run in, and `--setup` restores it before each run of a command that changes it.

  ```sh
  python3 scripts/allocations/compare.py target/type-sizes/base-lore target/type-sizes/change-lore \
      --cwd <repository> -- <lore arguments>
  ```

- Measure plain builds: run these scripts outside `scripts/lore-crate-flags/cargo.py`, with neither `RUSTC_WRAPPER` nor `RUSTC_WORKSPACE_WRAPPER` naming its compiler wrapper, whose options slow CPU-bound code, and time binaries a plain build built into a target directory of its own ([The fastest `dev` builds](running-tests.md#the-fastest-dev-builds)).
- For a change to a `*_boxed_in_debug` or `*_stacked_in_debug` form or its callers, also check at `release`, which alone compiles the versions without debug assertions, and measure the sizes with that profile's settings:

  ```sh
  cargo check --release --workspace --all-targets
  CARGO_PROFILE_DEV_DEBUG_ASSERTIONS=false CARGO_PROFILE_DEV_OVERFLOW_CHECKS=false \
      CARGO_PROFILE_DEV_PANIC=abort python3 scripts/type-sizes.py build <label>
  ```

  The instruction gate builds with debug assertions, so it counts the erased versions.

- Add a size test only where the smaller layout depends on a structure a later edit could undo unnoticed: a hand-written future, a `let`-`else` in place of a `while let`, a future pinned by its caller, a boxed cold path.
- Make a size test relative: construct the future without polling and compare `size_of_val` with the futures and types it must not hold. Do not use a fixed byte budget. Layouts differ per platform.
- Confirm that a size test fails without the change.
- Treat clippy's `large_futures` threshold as a backstop. Satisfy it by boxing a cold path, never a hot one.
- Treat debug builds as bounded only by not overflowing the stack.

```rust
assert!(
    size_of_val(&step) < 2 * size_of::<DiffItem>(),
    "the step holds {} bytes for an item of {}",
    size_of_val(&step),
    size_of::<DiffItem>()
);
```

## See also

- [Task spawning](tasks.md): the `lore_spawn!` macros and `JoinSet`.
- [Engineering principles](engineering-principles.md): performance and determinism.
