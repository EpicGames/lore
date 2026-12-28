# File I/O engine

The `lore-io` crate is Lore's file I/O engine: positional, owned-buffer file operations whose futures suspend on wakers alone and are therefore independent of the runtime driving them. It is the intended replacement for every `std::fs` and `tokio::fs` call inside the library. `lore-storage` is the only crate depending on it so far, so beyond that crate's paths it is exercised by its own conformance suite and benchmark example.

Measurements quoted here are summaries. `lore-io/BENCHMARKS.md` holds the results, the protocol, and the experiments behind them.

## Driver and backend selection

`IoDriver` is the entry point. It holds an `Arc<DriverInner>`, an enum with one variant per backend, and every operation dispatches through a match on that enum rather than through a trait object. Cloning an `IoDriver` increments a reference count, and clones share the backend.

| Backend | Selector | Implementation |
| --- | --- | --- |
| `psync` | `BackendKind::Psync` | Positional syscalls on the shared syscall pool. `pread`/`pwrite` through `FileExt::read_at`/`write_at` on Unix; `ReadFile`/`WriteFile` with the crate's own `OVERLAPPED` on Windows. |
| `uring` | `BackendKind::Uring` | Linux only. Positional read, write and sync submitted to sharded `io_uring` instances; everything else forwards to `psync`. |
| `iocp` | `BackendKind::Iocp` | Windows only. Positional read and write issued as overlapped operations against one I/O completion port; everything else forwards to `psync`. |
| `auto` | `BackendKind::Auto` | Selects `psync` on every platform. |

`auto` selects `psync` everywhere, and the completion backends are opt-in. The two measurements disagree on that choice. Synthetic phases favour the completion backends: on Linux the ring measures 1.60× the syscall pool for commit-shaped reads on ext4, and on Windows `iocp` reaches 1.76× and 4.80× on the synthetic read phases while running two threads against a saturated thirty-two. The smoke suite, driving the real call sites end to end, measures a regression under them and recovers under `psync`. A whole-workload result outranks a per-operation one, so `psync` is the default.

That leaves an open question rather than a closed one. The two measurements disagree, and where the end-to-end cost sits has not been profiled — the candidates include the submission path, the completion handoff, and the control-plane operations that forward to the pool on both completion backends. `BackendKind::Uring`, `BackendKind::Iocp` and `LORE_IO_BACKEND` select them explicitly, so that investigation needs no code change to run its A/B.

The behavioural selection criterion sketched for Linux — submit one read, observe whether it completed during the submit syscall, and choose per machine — remains the shape a future automatic rule would take, and it classifies tmpfs correctly without enumerating filesystems. It is only worth building once a completion backend wins the end-to-end measurement.

`IoDriver::from_env` reads `LORE_IO_BACKEND`, accepting `auto`, `psync`, the empty string, `uring` on Linux and `iocp` on Windows; any other value is an `InvalidInput` error naming the accepted set. A backend absent from the build is rejected rather than silently falling back, so a value that selects a ring on Linux cannot mean something else on macOS. `IoDriver::global()` initializes one driver per process from the environment on first use; an unrecognized value is reported and the probed backend is used instead, because the variable exists for diagnosis and rollback and a typo in it must not fail a host application's first file read. `backend_name()` returns the resolved backend for logs and benchmark labels.

## Windows handles are overlapped

Handles the driver opens carry `FILE_FLAG_OVERLAPPED`, and the data path issues `ReadFile`/`WriteFile` through `overlapped.rs` rather than `std`'s `seek_read`/`seek_write`. Both halves are required.

A handle opened without the flag is a synchronous file object, and the I/O manager serializes every operation on it. That contradicts the property this API is built on, a shared handle carrying concurrent operations at disjoint offsets, and the serialization measures 2× warm and 3× cold. `pread` on a shared descriptor takes no equivalent lock, so no Unix platform pays it.

`std`'s positional calls cannot be used on such a handle. They place the offset in an `OVERLAPPED`, pass no event, and report `ERROR_IO_PENDING` as an ordinary error. That status means the kernel has accepted the request and still owns the buffer, so a caller treating it as a failure frees memory the kernel is about to write into. Each operation therefore owns its completion: its own `OVERLAPPED`, a per-thread manual-reset event, and a `GetOverlappedResult` wait that a pending operation cannot return past. A null event signals the file handle instead, which two concurrent operations on one handle cannot share. A failed wait cancels and waits again rather than returning while the kernel can still touch the buffer.

The wait blocks, which is the purpose of the syscall pool. It runs on every operation: a buffered read on an overlapped handle reports `ERROR_IO_PENDING` in every case measured, at every thread count. Each positional operation therefore parks the thread running it until the kernel completes it, and the pool cap bounds how many the pool has in flight; a thread that runs its own jobs, as the syscall pool section describes, adds one. Removing that bound is what the `iocp` backend does.

Two further consequences. Overlapped handles maintain no file cursor, so `positional_reads_have_no_cursor` in the conformance suite pins a property of the handle as well as of the API. And these operations work on synchronous handles, which they must, because the whole-file composites open their own.

## Share modes are the call site's

`CreateFileW` opens exclusive by default. `std` passes `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE` on every handle, so a Rust program on Windows behaves like a Unix one, and the driver's default does the same. Exclusion is opt-in, stated by the call site that needs it through `OpenOptions::share_mode`.

That direction is the one the platform's rule makes safe. Windows checks sharing both ways: an open fails when the access it requests is outside an existing handle's share mode, and equally when its own share mode omits a right an existing handle was already granted. The second half is the one that catches you out, because it fails opens that have nothing to do with what the file contains — a read-only open declaring only `FILE_SHARE_READ | FILE_SHARE_DELETE` is refused whenever anything else holds the file with write access. Most files Lore opens are files it does not own: working-tree files an editor, a build tool or the engine holds at the same moment. A narrow default therefore turns an ordinary stage, commit or reset into a failure over a handle Lore has no say in, and — since `ERROR_SHARING_VIOLATION` is what the transient classifier exists for — only after the full retry budget. Sharing by default and excluding deliberately puts the platform-specific failure where someone chose it.

The pack store is where it is chosen. A packfile is the store's own and no other process may write one while Lore holds it open, so both opens in `packstore.rs` name `FILE_SHARE_READ`. The race a strict reader would have prevented elsewhere is caught rather than prevented, by reads that ask for an exact length and fail short — `a_file_shorter_than_its_measured_size_fails` pins that, and it is the mechanism the chunker's exact reads exist to provide.

The whole-file composites build their options through `to_std_blocking`, which carries the share modes without the overlapped flag those synchronous handles cannot use.

One ceiling remains. Concurrent reads against a single file plateau near 91k ops/s on Windows regardless of handle or thread count, while the same reads across distinct files scale to 477k. That is a cache-manager property no backend can avoid, and it bounds any single-file workload on the platform. The storage layer's reads are not of that shape: addresses are hash-distributed over 256 pack-file groups whose files roll at 3 GiB, so a server holds thousands of files and concurrent reads scatter across them. The ceiling is specific to Windows; on macOS, spreading the same reads over one file per thread raises throughput rather than lifting a plateau.

## Buffer ownership

Completion-based backends hand the kernel a pointer into a buffer and keep it there while the operation is in flight, so the API cannot borrow caller memory. The two directions resolve that differently, because the memory has different origins.

**Writes take the caller's buffer by value** and return it on completion. `StableBuf` marks the types whose backing memory does not move for the value's lifetime; `Bytes` and `Vec<u8>` implement it. The data belongs to the caller, so there is nothing to allocate.

**Reads allocate their own buffer, inside the submitted job, and return `Bytes`.** No caller buffer is involved, which satisfies the completion contract directly: the job owns the memory until the kernel is done with it. Two consequences follow:

- The allocation happens on the thread that receives the kernel's copy. The process allocator is rpmalloc (`lore-base/src/allocator`), which caches spans per thread, so buffer reuse is thread-local without this crate managing it.
- `Bytes` is the type the storage layer traffics in, so nothing is copied at the boundary. `BytesMut::freeze` makes the conversion free.

Read buffers are allocated uninitialised through `buffer::uninit_buffer` and truncated to the byte count before becoming `Bytes`, so no uninitialised byte is observable. Zeroing first would write every byte twice, approximately a tenth of the benchmark's CPU time.

There is no buffer pool. The process allocator's per-thread span cache already provides the locality one would supply.

The capability this shape does not offer is reading into memory the caller already owns — filling a window in place. Nothing requires it; a chunker port that does would need the API extended.

## File handle operations

`IoFile` pairs an `Arc<std::fs::File>` with the driver that runs its operations: the one whose `IoDriver::open` opened it, or the one `IoFile::from_std` wrapped a caller's file for. Cloning shares the handle. There is no file cursor: every operation is positional, and concurrent operations on one handle at disjoint offsets are safe and unordered.

| Operation | Behavior |
| --- | --- |
| `read_at(max_len, offset)` | Reads up to `max_len` bytes, returning what arrived. Fewer than `max_len` means the file ended; empty means the offset was already at or past the end. |
| `read_exact_at(len, offset)` | Loops until `len` bytes are read. `UnexpectedEof` if the file ends first. |
| `write_at(buffer, offset)` | Writes the buffer contents. Returns the buffer and the byte count. |
| `write_all_at(buffer, offset)` | Loops until the whole buffer is written. `WriteZero` if the file stops accepting bytes. |
| `sync_data()` / `sync_all()` | `fdatasync` / `fsync`. |
| `metadata()`, `set_len(len)` | Handle-scoped `stat`, and resize. Extending leaves a hole that reads as zeros, which holds storage on Windows for a file that is not sparse. |
| `set_len_sparse(len)` | Resize with the file marked sparse first on Windows, so the hole extending leaves holds no storage there either. |
| `empty(len)` | Empty the file and size it to `len`, every range a hole that reads as zeros, with the file deallocated whole first on Windows. |
| `next_data(offset, cursor)` | The next range the file system holds data for, a walk of the file keeping `cursor` between calls. |

Reads take their length as an argument and writes take theirs from the buffer: a read has no length to infer until the caller states how much it wants, and a write already holds the bytes.

On `psync` the looping forms complete in a single backend dispatch, because the loop runs inside the submitted job, which already owns the buffer and the thread. A short read there costs another syscall rather than another round trip through the pool. On the completion backends each pass is its own submission, because the buffer must travel into the operation entry for the kernel to write into it.

There is no preallocating operation, which is a deliberate departure from the operation set the proposal lists. `posix_fallocate` reserves blocks only on some Linux filesystems — on ZFS it reserves nothing, and is indistinguishable from `set_len` — so an operation named for reservation would guarantee different things on different mounts and no test could pin it portably. Nothing in the workspace requires reservation: the one site that sizes a file up front, the defragment output in `lore-storage/src/defragment.rs`, does so to obtain a hole that reads as zeros. A caller that needs blocks committed should receive an operation named for that guarantee.

Path-scoped operations live on the driver: `open`, `metadata`, `stat`, `symlink_stat`, `holds_name_exactly`, `names_one_entry`, `rename`, `copy`, `remove_file`, `create_dir_all`, `remove_dir`, `remove_dir_all`, `set_permissions`, `make_owner_writable`, `read_dir`, `read_dir_names`, and on Windows `filesystem_of`. `filesystem_of` answers the name of the file system on the volume that holds a path, such as `ReFS`, and opens no file. `names_one_entry` answers whether two paths name one file, symbolic links followed, from the device and inode numbers on Unix and the volume serial number and file ID on Windows. `make_owner_writable` lets a removal its permissions refused be retried: it adds the owner's write permission to a directory on Unix and clears the read-only attribute on Windows, through a handle opened without following a symbolic link, where `set_permissions` follows a symbolic link or junction to what it stands for. `OpenOptions` mirrors the `std::fs` builder for `read`, `write`, `create`, `create_new`, and `truncate`.

`stat` answers the kind, length, modification time and permission bits of what a path names, with links followed, as a `Stat` that holds what `std::fs::Metadata` holds for each. On Windows, `metadata` opens the path, queries the handle and closes it, and every filesystem filter driver sees the open and the close; `stat` queries an absolute path with one `GetFileAttributesExW` instead, which opens no handle, and answers every path that call can't answer exactly — a reparse point, a path it can't take as it stands, any failure but the name not being there — as `metadata` does. The file system answers that query without an open, unless a filter driver declines it and the system opens, queries and closes the file instead, still within the one call. Elsewhere `stat` is `metadata`. `symlink_stat` answers the same for the name itself, a symbolic link described rather than followed, as `std::fs::symlink_metadata` does. Its kind is the one the name gives: on Unix a symbolic link is `Other`, and on Windows a symbolic link or junction made to a directory is a `Directory`, as Windows removes and renames it. On Windows it is the one `GetFileAttributesExW` wherever that call answers, a reparse point included.

`read_dir` returns a `DirStream` rather than a list. A listing reads the directory and describes each child as a `Stat`. On Unix that is one `getdents` plus a stat per child, and the stats are most of it. On Windows each child is described by the record the directory search returns, and only a symbolic link, or a name whose last-write time `SystemTime` can't hold, is stat'd. The search is opened with `FIND_FIRST_EX_LARGE_FETCH`, which `std::fs::read_dir` leaves out, so the system queries the directory with a larger buffer, and a wide directory takes fewer queries, each of which every filesystem filter driver on the volume sees. A relative path, and a path whose search pattern `FindFirstFileExW` can't take as it stands, is listed by `std::fs::read_dir` instead. The stream resolves a chunk of entries per dispatch and holds one chunk, so a directory of any width costs the same memory and a consumer that stops early stops the walk. Entries carry what a name refers to, following symbolic links, or `None` where that could not be resolved — a symbolic link with no target, or a name unlinked between the listing and the stat. An entry the walk could not read is yielded as an error rather than skipped, because skipping is indistinguishable from the name not being there, and a scan deciding what changed cannot afford that confusion where a listing can.

`read_dir_names` returns a `DirNames`, the same stream over the same walk, whose entries carry only a name and its kind, a symbolic link not followed, and no `Stat`. On Unix the kind is the `d_type` the directory read returns, and only a child whose file system leaves it unknown is stat'd, without following a link. On Windows the search's record gives it, and nothing is stat'd. A caller that needs only names, or needs to know only which children are directories, lists with it, and stats a link whose target matters.

The operations of the backend surface dispatch through the backend, including the metadata ones. A completion backend keeps those on the syscall pool regardless, because a ring-submitted `statx` is punted to a kernel worker making the same blocking call. Routing them anyway allows a backend to override any of them, makes a driver instance self-contained rather than partly bypassed, and leaves the syscall pool reachable only from the backends. The operations every backend runs the same way go to the psync backend directly, outside the backend surface, and a backend cannot override them: `write_file_segments_atomic`, `write_file_segments`, `write_file_bytes_unbuffered`, `write_file_bytes_stamped`, `write_file_bytes_unbuffered_stamped`, `set_len`, `empty`, `next_data`, `remove_dir_all_keeping`, `names_one_entry` and `filesystem_of` run on the syscall pool, and `remove_dir_all_in_background` on a thread of its own.

## Whole-file composite operations

These driver operations complete a whole file in a single dispatch, matching the atomic whole-file patterns the storage layer uses and keeping small-file scans at one dispatch per file rather than separate open, stat, and read round trips.

- `read_file_bytes(path)` — open, stat, read to the stat length, close. Returns `Bytes` without copying. A file that shrinks mid-read fails with `UnexpectedEof`.
- `write_file_bytes(path, data, durable)` — create or truncate, write, `fdatasync` when `durable` is set, stat, close. Returns the resulting `Metadata`.
- `write_file_bytes_unbuffered` — as `write_file_bytes`, past the file cache on Windows.
- `write_file_bytes_stamped` and `write_file_bytes_unbuffered_stamped` — as the two above, for a volume that settles the time of a write when the handle closes, as ReFS does. On Windows the time of last write is set on the handle to the system clock in place of the stat, so the `Stat` they return holds the time the file keeps once closed. Where the volume refuses the set, or the clock reads a time `SystemTime` can't hold, the time is read on the handle as the two above read it.

Their callers are the shapes they were built for: `write_all_to_file` writes an unfragmented fragment's content in the materialization path with the write its read options name, `write_file_bytes` also writes Lore's own small files, such as configuration files and markers, and `read_file_bytes` reads a fan-out level marker, a file that is one 16-byte header.

Each is bounded by `WHOLE_FILE_LIMIT`, 8 MiB, and fails with `InvalidInput` above it. Each holds the thread running it, a pool thread unless the caller runs its own jobs, and the whole file resident for its duration, so a large file would occupy one of the pool's threads for the transfer; such a caller wants `open` with `read_exact_at` or `write_all_at`. The write's size check runs before the open, so a rejected call cannot have truncated an existing file.

## Syscall pool

`SyscallPool` is a bounded pool of threads dedicated to blocking syscalls, independent of any tokio pool. One process-wide instance backs every operation on the `psync` backend and every control-plane operation on `uring` and `iocp`.

| Property | Value |
| --- | --- |
| Maximum threads | `min(2 × cores, 16)`, from `available_parallelism` (2 when unavailable), unless configured |
| Spawn policy | On demand: a submission spawns a thread only when no thread is idle and the cap is not reached |
| Thread names | `lore-io-<n>` |
| Queues | Three unbounded `SegQueue`s, top, high and normal priority, each drained FIFO without a lock |
| Take rule | Top first; between high and normal, normal once its oldest job has waited more than W times as long as high's, W 24 unless `LORE_IO_POOL_WAIT_WEIGHT` sets it |
| Priority | The higher of the operation's default, high for a read and normal for a write, and the caller's scope |
| Keep-alive | A thread exits after 10 seconds with no work, counted from its first park after its last job or after a wake that found none |

Pooled rather than inline execution is deliberate: a syscall against cold media or a network filesystem blocks for milliseconds or indefinitely, and running it inline on an async worker would allow a small number of such operations to stall the runtime. By default the cap is an eighth of the tokio blocking pool's 128-thread ceiling, and the pool is dedicated, so file I/O does not compete with unrelated blocking work for threads.

A job takes the higher of its operation's default and the priority scope its submitting thread is polling, so a priority only goes up. The priority orders the pool's jobs alone: the positional reads and writes `uring` and `iocp` issue themselves take none, and nor do the syncs `uring` issues. On Windows, `IoFile::write_padded_at`, the write of a file opened unbuffered, runs on the pool for every backend, `iocp` included, and takes a write's priority. A read, an operation that only looks, such as reading, checking a file, opening one only to read, or listing a directory, defaults to high priority; a write, one that changes something, defaults to normal. `top_priority` and `high_priority` each wrap a future so that the jobs it submits while it is polled, including those of the futures it awaits inline, take at least that priority, and nested scopes keep the higher. Work a future hands to a task of its own isn't covered, except a task wrapped in `carry_priority` as it is spawned inside the scope. The pool decides no priority: the operations and the call sites do, and [ADR-00051](../decisions/00051-syscall-pool-takes-jobs-by-priority-and-wait.md) records the rule and the defaults.

Leave an operation at its default unless what waits on its jobs calls for another priority. The defaults put reads ahead of writes, since a write usually waits on a read. Lift to top only work that other queued work waits on and that comes as a few short jobs, such as the block loads a walk of the revision tree takes its work from, and the index loads of the stores, which every lookup and store of a key in the loaded bucket waits on. Top has no wait rule, so its jobs run ahead of every high- and normal-priority job however long those have waited, and a scope that queues many of them holds all other work back while they run. Lift to high the writes that the end of an operation waits on and that would otherwise wait behind a backlog of smaller writes, as the fragments of a large file do while cloning. A scope can't lower a priority, so work that can wait stays at its default. Wrap a task spawned inside a scope in `carry_priority` when it does the scope's work, such as the tasks of a fetch's pipeline; a task spawned without it takes the defaults.

Between high and normal priority the rule weighs the waits of each queue's oldest job, which a `SegQueue` can't show. Each queue keeps the submission time of the job taken from it last and of the last push that found it empty, as atomic stores, and its oldest job was submitted no earlier than the later of the two, first in, first out. A take reads the clock once, uses the time for the rule and for the job's wait, and stores it in the pool's clock word by a compare-and-swap when it is at least 10 µs newer, so the word never moves back. A submission stamps its job with that word rather than reading the clock. The word lags the latest take by up to 10 µs, or by the time a taker spends between its clock read and its compare-and-swap, so a wait reads at most the time since the latest take, plus that lag, longer than it was. A thread that finds the queues empty marks the word fresh as it announces itself idle, and a job stamped then counts its wait from the first take that weighs or takes from its queue, which replaces the mark with its own time by a compare-and-swap. Such a wait can read shorter than it was: when a backlog of top-priority jobs keeps every thread from that queue, by up to the time the backlog takes. A thread reads the clock once as it first parks after a job or after a wake that found no work, and a parked thread reads it again only when its park returns unclaimed, to check its keep-alive against that time.

No job takes a lock, though a take waits for a push that has claimed a slot until that push writes it, and a push waits until another push installs the queue's next block, each for as long as the pushing thread is descheduled. A thread with no work sets its bit in an idle mask and parks, and a submitter claims a bit and unparks its thread. The thread reservations and the threads lent share one atomic word, and the job's own state is one atomic word beside its result and its waker. A job allocates its task, and a queue allocates a block of 31 entries for each 31 jobs pushed into it, freed as it drains. Pushers that meet at the end of a block each allocate the next one, and all but one free theirs. `examples/pool-contention.rs` measured 1.03 allocations per job from one submitter and 1.04 from 256.

One kind of thread runs its jobs itself: a thread that isn't an async worker and blocks until the operations it starts finish, such as the thread SWFS calls a mount's callbacks on, which polls the callback's future in `block_on`. Handing its job to a pool thread costs two thread hand-offs and frees nothing, since the thread only waits. Such a thread wraps its work in `run_file_operations_on_this_thread`, and `submit_read` and `submit_write` then run each job it submits before returning, on every pool. Jobs submitted by other threads go to the pool, including those of tasks the wrapped work spawns, which run on runtime workers. [ADR-00041](../decisions/00041-thread-that-blocks-for-file-operations-runs-them.md) records the decision.

A pool thread runs the idle hooks set by `set_idle_hooks` around its waits for work: `begin` as it finds no work and begins waiting, and `end` once it has a job after a wait, before running it. A thread that takes a job queued as it ends its last job runs neither. `lore-base` sets them where rpmalloc is the global allocator, to leave the thread's allocator heap to a reap while it waits.

`submit_read` and `submit_write` return a `SyscallTask<T>`, which resolves through an ordinary waker and therefore runs under any executor — the multi-thread runtime in production, and the single-threaded runtimes `#[tokio::test]` creates. Work is wrapped in `catch_unwind`, so a panic of the work resumes on the awaiting task rather than terminating the thread that ran it.

`pool_stats()` returns a `PoolStats` snapshot: queued and executing jobs, live threads, the thread and queue high-water marks, the cap, and the threads lent from it, with the queues of every priority counted together. Each field is an atomic read on its own, so the fields of one snapshot need not agree with each other. The queue mark is raised after each push that woke no idle thread, and only with a read-modify-write when the depth exceeds it. The thread mark is updated when a worker thread starts, so it excludes threads the operating system refused to start. The high-water figures help check whether the cap limits a real workload: a deep queue alongside idle threads indicates that the cap isn't the limiting factor. A job a thread runs itself is in none of the counts.

`PoolStats` also carries totals since the pool was created: jobs submitted, jobs started, jobs that queued with no thread idle and no room under the cap to start one, submissions whose new thread the operating system refused, and the time the started jobs spent queued before a thread took them. Submissions and saturations are counted in sixteen padded shards, and the jobs started and their waits in a slot per thread, which only that thread writes, with a load and a store. Rates can be calculated from these totals. The increase in queue wait divided by the increase in started jobs gives the mean wait over any interval.

`take_pool_queue_high_water()`, `take_pool_threads_high_water()` and `take_pool_max_queue_wait()` each return a peak since their previous call. An instantaneous snapshot can miss a burst much shorter than the interval between samples. A high-water mark that only ever rises won't record the burst unless it sets a new peak. Each of these peaks holds until it is read, so each has a single reader. The depth and thread peaks restart from the current level, and the wait peak from zero. The maximum wait includes the oldest job of each queue, bounded from above as the rule bounds it, so a pool whose threads are all blocked reports how long its oldest job has waited even though nothing has started. `lore-server` reads all three peaks and the totals from metric callbacks that run once per collection. Collections run at the metrics reader's `sample_interval_millis` interval. The metrics are published under `lore.io.pool`.

The pool size is fixed at first use. A process may name the size in place of the formula through `TokioSettings::io_threads`, which is lore-server's `[tokio] io_threads`; the core runtime passes it to `set_default_max_threads` as it is built, and a size above 128 asks for 128. `LORE_IO_POOL_THREADS` overrides either, rejecting zero and anything above 128 — the ceiling of the pool this engine replaces, so the override cannot size the engine above it — and reporting an unusable value before falling back to the configured size or the formula. The override is for measurement and rollback; sizing for a deployment belongs to the `ThreadCounts` apportionment in `lore-base/src/runtime.rs`, which the engine joins when the blocking pool shrinks to its residual. Under a thread limit, the blocking pool and a fixed net pool keep their requests, and the syscall pool splits the rest evenly with the core workers, and with a server's net pool of one thread per processor, each up to its request: at a limit of 16 a command with one storage connection runs the pool at 5 threads, and at 44 on a large host at its full default of 16.

Three findings shape the formula:

- No single cap is optimal. Warm work favours fewer threads and cold work more, and the two can pull in opposite directions on one machine.
- The ceiling of 16 costs single digits against 32 on every phase measured, and the threads are the return, since this pool shares a process-wide budget.
- Falling below the workload's concurrency costs sharply — cold reads measure 0.54× at 8 threads and 0.65× at 4 against workloads offering 64 and 128 in flight. That ratio is pool size against in-flight requests rather than against core count. The formula reaches those sizes on machines of four cores and fewer and has no floor to prevent it.

The core count includes cores that compute slowly. A thread parked in `pread` waits on a device rather than occupying a core, so a slow core still carries a request. Cached reads are core-bound and peak near the performance-core count on Apple silicon, but sizing this pool to that peak costs a fifth of the device's cold read throughput. Core speed governs the `ThreadCounts` worker sizing instead.

## Runtime independence

The library depends on no async runtime. tokio is a dev-dependency, for the tests' own runtime. Nothing calls `Handle::current()`, spawns a task, or creates a timer. Operations are submitted from whatever thread polls the future, and completion arrives through a waker.

Submitted work and the slot its result is published into share one allocation: `Task<T, F>` in `pool/task.rs`, held by a queue as a `Job` to run and by the future as a `Completion` to read, with an atomic state word in place of a lock. The completion backends follow the same shape, with one entry per operation carrying the buffer, the file handle and the result slot.

`operations_complete_under_a_foreign_executor` in the conformance suite drives reads, writes, whole-file operations and a cancellation under `futures::executor::block_on` with no tokio runtime present. Two consequences matter for the migration: the engine behaves identically on either side of the core/net runtime split, and a completion backend slots in behind the same API by delivering wakeups from a reaper thread rather than from a pool thread, with no change to callers.

## Replacing `std::fs` and `tokio::fs`

A file operation in Lore is currently either a `tokio::fs` call or a `lore_spawn_blocking!` closure. Both execute the syscall on the tokio blocking pool, sized `min(2 × (cores + 1), 128)`, which costs two cross-thread handoffs per operation and sets a parallelism ceiling from a thread-count formula — 10 threads on a four-core machine, where cloning that materializes tens of thousands of fragments needs far more requests in flight to keep the device busy.

The proposal's survey found 34 distinct file I/O sites across `lore-storage`, `lore-revision`, and `lore-base`, none of which leak file types across a public API boundary. The migration is therefore entirely internal, and lands per subsystem — pack store, local stores, defragment, fragment engine, revision file operations — each slice green against the full test suite before the next.

Most sites are mechanical: the pack store already uses positional I/O and maps one-to-one onto `read_at` and `write_at`. Three required a structural decision, and all three have landed:

- **Defragment data path** — the file sink issues concurrent positional writes to disjoint offsets on one shared `IoFile`, with no memory-mapped variant, so there is one sink and no page-fault stalls hidden from the scheduler. On Windows its handle is overlapped and carries its own `OVERLAPPED`, so those writes overlap as they do on Unix; the synchronous handle `seek_write` requires would have the kernel serialize them. The output is sized up front with `set_len`, or with `set_len_sparse` for a storage API get, and the sink's byte-count check turns an uncovered range from a silent zero-filled hole into a failure.
- **Bucket deserialization** — the position-dependent sequential reads became one `open_read_head` that returns the handle, the size and the head bytes together, with a vectored scatter straight into the bucket's `GrowVec` chunks for anything the head does not cover.
- **Whole-file read-then-hash** — a whole-file mapping feeding a single hash call became `lore-storage/src/chunker.rs`, which streams windows and cuts content-defined boundaries identical to running `FastCDC` over the whole file. Its reads are `IoFile::read_exact_vectored_at` scatters into the window they fill, so the window travels into the operation and comes back with it rather than being read into by a blocking call.

File locking changed mechanism rather than structure: blocking `flock` with thread-sleep retries became `LOCK_NB` with async retry, so no lock acquisition occupies a pool thread.

Directory enumeration is a driver operation. A listing is not one syscall but a read of the directory plus, on Unix, a stat per child, so running it inline puts a walk's worth of blocking calls on an async worker — the dirty scan does this per directory level across a whole working tree. `read_dir` forwards to the syscall pool on both completion backends, as the other control-plane operations do, `io_uring` having no `getdents`. What it resolves per entry is work most of its callers need, so the listing carries it rather than leaving each caller to ask again; a caller that needs only names and kinds lists with `read_dir_names`, which resolves nothing more.

Two constraints bound the replacement. Operations with no asynchronous form — OS keyring access, AWS SDK initialization, service IPC pipe reads — stay on a residual blocking pool, two threads by default (`CORE_BLOCKING_THREADS`; `[tokio] max_blocking_threads` overrides it, and a `LORE_MAX_THREADS` too small for the fixed pools and 2 threads for each pool sharing the rest can apportion it down to one), core-count-independent because nothing that scales with load runs there, CPU work included. And `std::fs` remains correct in tests, build scripts, and CLI-process code outside the library thread model; the target is the library's own I/O paths.

Progress is observable as a shrinking match count. These are raw line counts over `lore-*/src` and `lore/src`, including imports and test modules, so they overstate distinct call sites and serve as a trend line:

| Crate | `tokio::fs` | `std::fs::` |
| --- | --- | --- |
| `lore-revision` | 7 | 26 |
| `lore-storage` | — | 51 |
| `lore-server` | 2 | 30 |
| `lore` | 3 | — |
| `lore-base` | 1 | 13 |

`lore-storage` and `lore-revision` are migrated; most of what their counts still show is test modules. The library calls that remain in `lore-storage` are the directory walks, the `Drop` implementation in `read.rs` that removes a temporary file where nothing can be awaited, the `exists` probes the store open paths take before creating a directory, the bucket-version probe in `local/immutable_store.rs`, and the permission helpers in `fs_util.rs`. In `lore-revision` they're `Metadata` in type position, the ProjFS provider, and the external root's resolution, which reads a few small files once per operation, and its lookups, which stat an instance's external directory; its `tokio::fs` count is entirely fixture setup in `repository/clone.rs`'s test module.

`lore-revision/clippy.toml` fences the `tokio::fs` methods the driver has an answer for, the same mechanism that excludes direct `tokio::spawn`. `canonicalize`, `hard_link` and `read_link` are not fenced, the driver offering nothing to use instead. `lore-storage` has no crate-level `clippy.toml` and so inherits the root one, which carries no filesystem entries.

## The `psync` backend

`psync` is the permanent engine on macOS, which offers no completion-based file I/O, and the fallback wherever completion-based I/O is unavailable. On Linux that is a common case rather than an exotic one, since Docker's default `seccomp` profile blocks `io_uring` syscalls and kernels older than 5.6 lack them. The permanence is measured: on macOS `psync` reaches the device's cold read ceiling, matching plain threads issuing the same `pread` at equal concurrency, and matches or exceeds `spawn_blocking` on every warm phase.

It is also the semantic reference. Every other backend is conformance-tested against the behaviour defined here.

## The `uring` backend

`uring` splits the operation surface. Positional read, write and sync are submitted to the ring; open, stat, directory operations and the whole-file composites forward to `PsyncDriver` and run on the syscall pool, because a ring-submitted `openat` or `statx` is punted to a kernel worker making the same blocking call and buys no parallelism over the pool. They remain defined on the backend rather than omitted, so that linked-SQE chains could replace them without the dispatch changing.

Three structural properties:

**Sharded rings, one per core, capped at 32.** The kernel executes synchronously-completing operations under a per-ring lock during submit, so a single ring serializes every page-cache copy regardless of how many threads submit. Where the filesystem completes a cached read during the submit syscall, the submitting thread performs the copy, so the shard count bounds how much copying proceeds in parallel. A thread stays on the shard it first used, keeping its submissions and inline drains on one ring.

**Inline drain of synchronous completions.** A page-cache hit is already complete when the submit syscall returns, so the submitting thread drains the completion queue immediately after its enter and resolves the future with no cross-thread round trip.

**A reaper polling the ring file descriptors.** Anything still pending is completed by one reaper thread polling the ring descriptors, which report `POLLIN` while a completion queue is non-empty. That is level-triggered and independent of how the kernel executed the operation, where eventfd notification misses task-work completions. Wakes reach the awaiting executor through plain wakers, so the futures stay runtime-independent.

Buffer ownership is what makes cancellation sound, and it follows the contract the rest of the crate uses: the operation entry owns the buffer and the file handle for the kernel's whole view of the operation. Dropping the future marks the entry abandoned rather than freeing anything, and whichever thread drains the completion releases the payload once the kernel is finished with it. The completion future returns the payload on every result, errors included, so a caller can resubmit the same buffer, which is what allows the read and write loops to retry `EINTR` as `psync` does.

Ring throughput depends on whether the filesystem completes a cached read during the submit syscall. ext4 implements `IOCB_NOWAIT` and completes inline, so no io-wq worker appears and the submitting thread performs the copy. ZFS does not, so every read is punted to io-wq — and io-wq grows its pool only when a worker blocks, which a cache hit never does, so a small number of workers perform all the copying.

The measured consequence is that the ring's advantage is workload- and filesystem-dependent. It measures up to 6.5× on synthetic phases where completion is inline, 1.60× on commit-shaped reads on ext4, and 0.70× to 0.90× on the remaining repository-shaped cases. Scattered writes are its weakest workload at every size and on both filesystems measured, while it wins the sequential write phase on ext4. `lore-io/BENCHMARKS.md` has the figures and the sweeps.

## The `iocp` backend

`iocp` uses the same data-plane split: positional read and write are issued as overlapped operations against one I/O completion port, and open, stat, sync, directory operations and the whole-file composites forward to `PsyncDriver`. Here the split is a platform constraint rather than a staging decision, because Windows has no overlapped `FlushFileBuffers`, `CreateFile` or metadata call; those block whoever issues them, so a pool thread is the appropriate place for them.

The backend shares its submission machinery with `overlapped.rs` — the handles, the per-operation `OVERLAPPED`, and the kernel-owned buffers. What differs is what happens after the submission: a wait on a pool thread there, a packet on a port here.

Because a positional operation on this platform always defers, `psync` parks the thread running the job across every operation, a pool thread unless the caller runs its own jobs, and the pool's cap bounds how many the pool has in flight. `iocp` holds no thread across an operation: submission costs one syscall on the calling thread, and the completion arrives as a packet. It measures 1.76× and 4.80× on the two synthetic read phases while running two threads — one reaper, and one pool thread serving the open — against a syscall pool saturated at thirty-two with a queue up to 99 deep. For a library sharing a process-wide thread budget with a host application, the thread count is as material as the throughput.

Four structural properties:

**Submission on the calling thread.** `ReadFile` returns `ERROR_IO_PENDING` without waiting for the device, so issuing an operation does not block the executor thread that polls the future.

**One port and one reaper.** A completion port has no per-instance submission lock, so there is nothing for sharding to relieve. The reaper count is one because the drain is batched: `GetQueuedCompletionStatusEx` takes up to 64 packets per syscall, and threads sharing a port divide the arriving packets between them, so each wakes for a partial batch and the syscall count rises with the thread count while the work does not. `LORE_IO_IOCP_REAPERS` overrides the count for measurement.

**Inline completions are skipped, which is a correctness requirement.** `FILE_SKIP_COMPLETION_PORT_ON_SUCCESS` prevents an operation the kernel finishes during the issuing call from also queueing a packet. Without it the submitting thread would complete the operation and the reaper would complete it again, freeing the entry twice. An open, or a `from_std` wrap, that cannot set the mode fails rather than proceeding. `FILE_SKIP_SET_EVENT_ON_HANDLE` accompanies it: nothing here waits on the file handle's event, and leaving the I/O manager to signal it would make the handle a write-shared cache line between the concurrent operations this API exists to allow.

**A bound file takes I/O through its driver alone.** The reaper takes every packet carrying an `OVERLAPPED` for one of its own operation entries, so an operation another party issues on a bound file object would reach the reaper as a foreign pointer. An open keeps its handle inside the `IoFile`. `IoFile::from_std` is `unsafe` because the caller's handle, and any handle sharing its file object, stay with the caller.

**One allocation per operation and no type erasure.** The `OVERLAPPED` the kernel writes into lives at offset zero of the operation entry, so the pointer returned by the port is the entry, and a `repr(C)` prefix carries the completion function monomorphised for that entry's payload type. Buffer ownership follows the contract above: the entry owns the buffer and the file handle for the kernel's whole view of the operation, and an abandoned future marks the entry rather than freeing anything.

The backend's concurrency is its caller's task count, because nothing else holds an operation in flight. Throughput therefore rises with the number of tasks driving it up to approximately sixteen and declines past that, where `psync` is flat because its parallelism comes from the pool. That is the source of the 0.72× on the commit-shaped read phase, which drives one task per core; at sixteen tasks the same code measures 1.6× `psync` on the same shape. Reducing that sensitivity is outstanding work, and it is why `psync` remains selectable by name on the platform.

Cold, the two backends tie on the 64 KiB phase — both saturate a SATA SSD at 488 MiB/s, which is the expected result and a check that the warm figures are not an artefact of the harness — and `iocp` takes the 4 KiB phase by 2.27×, over ranges that do not overlap. That phase moves a third of the drive's sequential rate, so it is bound by requests in flight rather than by bytes, which is the same bound the warm result reports at a larger margin. Whole-file reads are a null in both cases, because both backends forward them to the syscall pool.

## Source pointers

- `lore-io/src/driver.rs::IoDriver`, `::BackendKind` — backend selection and operation dispatch.
- `lore-io/src/psync.rs::PsyncDriver` — the positional-syscall backend and the platform `read_at`/`write_at` shims.
- `lore-io/src/uring.rs::UringDriver` — the `io_uring` backend: shard selection, submission, inline drain, and the reaper loop.
- `lore-io/src/overlapped.rs` — the Windows positional operations, the per-thread completion event, and why `std`'s shims are unusable against an overlapped handle.
- `lore-io/src/iocp.rs::IocpDriver` — the completion-port backend: handle registration, submission, the entry layout the port round-trips through, and the reaper loop.
- `lore-io/src/pool.rs::SyscallPool`, `::takes_normal`, `::default_max_threads`, `::run_file_operations_on_this_thread` — the bounded pool, its wait rule, and the mark of a thread that runs its own jobs.
- `lore-io/src/pool/task.rs::SyscallTask` — the runtime-independent completion future.
- `lore-io/src/pool/scope.rs::top_priority`, `::high_priority`, `::carry_priority` — the scopes that lift a job's priority.
- `lore-io/src/buffer.rs::StableBuf`, `::uninit_buffer` — the write-side buffer contract, and the uninitialised allocation reads fill.
- `lore-io/src/file.rs::IoFile`, `::OpenOptions` — the positional handle operations.
- `lore-io/src/dir.rs::DirListing`, `::DirStream`, `::DirNames`, `::DirEntry`, `::DirName` — the chunked listing, generic over what it yields, its two forms, and what each yields.
- `lore-io/src/find.rs::Search` — the Windows directory search, and how a find record becomes an entry.
- `lore-io/tests/unit/conformance.rs` — the semantic reference every backend must satisfy; new backends join the `drivers` list.
- `lore-io/examples/bench.rs` — the comparison against `spawn_blocking` and against `tokio::fs`, one engine per process. Results, protocol and experiments are in `lore-io/BENCHMARKS.md`, alongside `examples/pool-sweep.sh` for the cap sweep and `examples/build-ab.sh` for an A/B of two builds.
- `lore-base/src/runtime.rs` — the core and net runtime accessors and the thread budget the engine is sized against.

## See also

- The enhancement proposal `docs/proposals/2026-07-24-tokio-runtime-split-and-async-io.md` records the decision, the thread-budget arithmetic, the rejected alternatives, and the migration slicing.
- [System design](../../explanation/system-design.md) — where the storage layer's fragment sizes come from.
- [ADR-00041](../decisions/00041-thread-that-blocks-for-file-operations-runs-them.md) — when a thread runs its file operations itself.
