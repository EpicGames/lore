# Lore CLI configuration reference

## Synopsis

```text
<repo>/.lore/config.toml   # per-repository client settings (written when the repository is created or cloned)
~/.config/lore/cli.toml    # user-level CLI settings (OS user config dir; Linux shown)
```

This page documents the **Lore CLI** client configuration: the per-repository `config.toml` and the user-level `cli.toml` that the `lore` binary reads. These are distinct from the Lore Server daemon's configuration — for server stores, endpoints, topology, and plugin backends, see the [Lore Server configuration reference](lore-server-config.md). The fields below are written by `lore repository create` and `lore clone`, or you edit them by hand; you don't need to read the source to look one up.

## Per-repository `config.toml`

### Location

The per-repository config lives at `.lore/config.toml`, inside the repository's `.lore/` folder. Lore creates it when you initialize a repository with `lore repository create` or clone one with `lore clone`, writing the remote URL, your identity, and the default `[store]` and `[file]` tables. The file is the path the client reads on every command; if it's missing, the client uses defaults for everything.

All keys are snake_case. The config structs are plain serde with no case renaming, so `max_capacity`, `eviction_delay`, and the rest appear exactly as written here.

### Top-level fields

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `remote_url` | string | none | URL of the remote repository this working tree pushes to and clones from. |
| `identity` | string | none (resolved when the repository is created or cloned) | The identity recorded on commits you make from this repository. |

#### `remote_url`

Set from the URL you pass when the repository is created or cloned (for example `lore://127.0.0.1:41337/my-project`). It may be empty: a repository created with `--offline` (or `--local`) has no remote, and the argument you pass names the repository rather than locating it — `lore --offline repository create my-project`, or no argument at all to name it after the current directory.

The scheme decides whether the client authenticates the server. `lores://` validates the server certificate, and is the scheme used when the URL has none. `lore://` doesn't: the client accepts any certificate on QUIC connections, and sends gRPC requests to the server, access tokens included, without TLS. Use `lore://` only for a server on the same machine, as in the examples on this page. With a `lores://` remote, the client refuses to connect if the server advertises a storage, revision, lock, repository, or notification endpoint whose scheme doesn't authenticate the server.

A `lore-unix://<upstream host>/<repository>` remote reaches a [machine server](../glossary.md#machine-server), a Lore server on the same machine that fronts the [upstream](../glossary.md#upstream) the host names, through the socket `LORE_UDS_SOCKET` names (see [Environment variables](#environment-variables)). Nothing on the socket uses TLS.

With no `remote_url`, commands that need the network fail with `NoRemote` rather than attempting a connection. That is a distinct error from `Disconnected`, which means a remote *is* configured but could not be reached.

Treat the field as fixed once the repository exists. Pointing an established repository at a different remote is not generally safe — the shared store is keyed on this value, among other things — so create or clone against the remote you intend to use rather than editing this afterwards. See the [Quickstart](../tutorials/quickstart.md) for how the remote URL is introduced.

#### `identity`

`identity` is resolved once, when the repository is created or cloned, and written into `config.toml` — it isn't refreshed on later commands. The resolution order is:

- If you pass `--identity` to `lore repository create` or `lore clone`, that value is written.
- Otherwise Lore uses the identity resolved from the server connection when the repository is created or cloned.
- If neither resolves to a non-empty value (for example, an offline create with no `--identity`), the field is left unset.

When `identity` is unset and you try to commit, Lore fails with: `No commit identity configured; pass --identity or set identity in .lore/config.toml`. Set the field by hand, or pass `--identity` on the command, to resolve it.

### `[store]` table

The `[store]` table tunes the repository's local stores — the on-disk immutable store (content-addressed fragments) and how much it may hold before eviction and compaction reclaim space.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `max_capacity` | integer (fragments) | `2000000` | Maximum number of fragments in the local immutable store. Eviction removes the least recently used fragments to hold the store near 70% of it. The periodic eviction pass treats a value below `1048576` as `1048576`. |
| `eviction_delay` | integer (seconds) | `30` | Interval between background eviction passes. The first pass runs one interval after the store opens. Under `--no-background-flush` a pass evicts in memory and leaves its index writes to the end of the command. |
| `max_size` | integer (bytes) | `10737418240` (10 GiB) | Maximum total size of the local immutable store's packfiles. Above it, compaction evicts the least recently used content toward 70% of it and rewrites packfiles to reclaim the space. |
| `compaction_delay` | integer (seconds) | `50` | Interval before a background compaction pass starts from the beginning. A pass that an earlier command stopped after its first step resumes as soon as the store opens. |
| `verify_write` | Boolean | unset (behaves as `false`) | Verify each write by reading the data back and rehashing it. |
| `cache_payloads` | Boolean | unset (behaves as `false`) | Keep the content of files commands fetch from the remote, and of those they write, in the store. Instances that share a store want this, so a second instance at the same revision reads the content locally instead of fetching it again. |

A command that finds the store over a limit as it loads it starts a pass at once rather than after the interval. A store already open in a process, such as the Lore service, takes the limits of the latest command that opens it to collect. It keeps the delays it was opened with until no command or mount holds it open.

An instance over a shared store collects to the shared store's limits, not these: the `max_capacity`, `eviction_delay`, `max_size` and `compaction_delay` of the `[store_config]` table in the store's `shared_store.toml`. `lore shared-store create` writes them, from its `--max-size` and `--max-capacity` options or the defaults above. A field left out of the table takes its default. Every instance over the store, and `lore repository gc`, takes a changed limit at its next command.

Eviction removes only content the remote also holds, which Lore fetches again when it's next read. Content held only locally, such as commits not yet pushed, counts toward both limits but is never evicted. Once it fills about 70% of a limit, eviction removes the remote content cached beside it. The store keeps its packfiles in 256 groups, and compaction rewrites a group's packfiles only once at least 10% of their bytes are no longer referenced.

The **Default** column shows the value `lore repository create` and `lore clone` write into a freshly generated `config.toml`. `lore clone --max-capacity` and `--max-size` write the given limits in place of the defaults, except over a shared store or with `--no-tracking`, where the clone writes the defaults and warns that the options had no effect. A new repository's `[store]` table already contains every field but `verify_write` and `cache_payloads` at these values, so editing the file means changing values that are already present rather than adding missing ones.

A clone puts about 2.8 fragments per file into the store. A clone that fetches more fragments than `max_capacity` evicts part way through, and each eviction pass writes the index buckets it changes while the clone writes its files. A `--max-capacity` above what the clone fetches keeps the store from evicting during the clone, and the instance keeps the larger store afterwards. In one measured clone of 1,162,160 files, the store kept 3,254,903 fragments, against 1.4 to 1.5 million under the default limit:

- the instance's `.lore` directory took 771 MB, against 585 to 599 MB;
- `lore repository gc` took 15 s and at most 0.7 GiB of memory and evicted nothing. Over the default instance, a first pass took 51 s to evict 154,575 fragments, and a second pass took 9 s and 0.3 GiB;
- `lore status` took about 2 s on both.

#### `verify_write`

`verify_write` is optional. When the key is absent, write verification is off — the same as setting it to `false`. Set it to `true` to have the store re-read and rehash every fragment it writes, trading throughput for an integrity check.

### `[file]` table

The `[file]` table controls how the client writes files into the working tree. Both fields are Boolean and default to `false`.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `direct_write` | Boolean | `false` | Write to target files directly instead of writing a temporary file and moving it into place, and on Windows write files past the file cache ([`direct_write` on Windows](#direct_write-on-windows)). Writes may not be atomic, so an error can leave a file in an inconsistent state. `lore clone` writes every file directly whatever this says. |
| `flush_write` | Boolean | `false` | Flush file data to disk after each write. Parsed from the config but not currently wired to any write path, so setting it has no effect today. |

#### `direct_write` on Windows

On Windows, `direct_write` also writes files past the file cache: unbuffered, with `FILE_FLAG_NO_BUFFERING`. A file of one fragment, at most 256 KiB, is written in one write. A larger file is written as its fragments arrive, one write at a time, each write joining the fragments that have arrived and follow each other in the file, with the sectors two fragments share written once both have arrived. The data goes to the device as it is written, and the lazy writer has nothing left to write afterwards. A file that `lore_storage_get_file` writes sparse is written through the file cache. Where the volume refuses unbuffered writes, as a network share or an unusual sector size does, the file is written through the file cache, and the client logs a warning once per command, and again each time commands that run at the same time in one process, such as the Lore service, alternate.

How much of a large file's data a clone written this way fetches ahead of its writes is bounded by the process's fragment budget, which `LORE_FRAGMENT_BUDGET_MIB` sets: a larger budget makes the clone faster and holds more memory ([Environment variables](#environment-variables)).

Measured on a Windows cloud VM writing to a network block-storage volume, a whole clone of a test view of 2.8 million files and 505 GiB, most files small and most bytes in large files, took 1,378 seconds written this way at the default budget, against 1,623 seconds for the same clone writing its large files through the file cache. Through the file cache, the clone used up the machine's free memory within about 210 seconds, and the lazy writer then wrote about 477 GiB. Written this way, at least 79 GiB stayed free, the lazy writer wrote about 4 GiB, and the clone's peak private memory was 5.6 GiB, against 5.0 GiB.

The cost is on the first read: a file written this way isn't in the file cache after the command, so its first read comes from the device. Measured on a Windows cloud VM with NTFS in a VHDX, reading about 22 GB of whole directories with eight readers right after a clone took 8.8 to 11.3 seconds from a clone written this way, against 6.3 to 7.2 seconds from one written through the file cache.

`lore clone --direct-file-write` writes the clone's files this way without setting this field. The new instance's `direct_write` stays `false`, and later commands such as `lore sync` follow it.

On Linux and macOS, `direct_write` writes files in place through the file cache.
### `[sync]` table

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `prefetch_tree` | Boolean | `false` | Before a sync walks the target revision, fetch all of its tree blocks and name tables in bulk requests instead of one per block as the walk reaches it. This fetches the whole tree whatever the view, so turn it on for instances whose syncs walk most of a large tree. |

### Shared-store table

A repository can point its immutable store at a *shared store* so working trees cloned from the same server store content only once on disk — deduplicated at the fragment level, across similar files and not just byte-identical ones. Those settings live in the `shared_store_to_use` table.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `use_shared_store` | Boolean | unset | Whether this repository uses a shared store rather than its own `.lore/` store. |
| `shared_store_path` | string | unset | Filesystem path of the shared store to use. When unset, Lore uses the system default shared-store location. |

The table key and both fields accept legacy serde aliases for backward compatibility with configs written by older clients:

| Current name | Legacy alias |
| --- | --- |
| `shared_store_to_use` (table) | `global_store_to_use` |
| `use_shared_store` | `use_global_store` |
| `shared_store_path` | `global_store_path` |

A config that uses the legacy names still loads. New configs use the current names.

Lore normally writes this table for you when you clone with `--use-shared-store` or `--vfs`, or with automatic use turned on by `lore shared-store set-use-automatically true`. For how shared stores work and how to set one up, see [Step 6 of the Quickstart](../tutorials/quickstart.md#step-6-set-up-a-shared-store-and-clone-a-second-working-tree); for running and maintaining many instances over one store, see [Run parallel instances over a shared store](../how-to/run-parallel-instances-over-a-shared-store.md); for the `lore clone` and `lore shared-store` flags, see the [Lore CLI command reference](lore-cli-commands.md).

## User-level `cli.toml`

### Location

`cli.toml` lives in the OS user config directory, under an application directory named for Lore — **not** in any project's `.lore/` folder. On a typical Linux setup that's `~/.config/lore/cli.toml`. The directory differs by platform:

| Platform | `cli.toml` location |
| --- | --- |
| Linux | `~/.config/lore/cli.toml` (or `$XDG_CONFIG_HOME/lore/cli.toml`) |
| macOS | `~/Library/Application Support/com.epicgames.lore/cli.toml` |
| Windows | `%LOCALAPPDATA%\Epic Games\lore\config\cli.toml` |

On Windows, Lore keeps its configuration and its data, such as logs and shared stores, below the folder `%LOCALAPPDATA%` names. Where the variable is unset, empty or not an absolute path, Lore asks Windows for the Local AppData folder instead. The two are the same folder unless the environment sets the variable to another one. A command carried out by the service uses the service's value.

The file is optional; when it's absent, Lore uses the defaults below.

### Fields

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `pager` | string | `less -R` (Unix and macOS), `more.com` (Windows) | The pager program Lore pipes long output through. |

`pager` is the only field Lore reads from `cli.toml` today. The CLI's other behavioral settings — JSON output, log level, debug logging, and non-interactive mode — are set per invocation through command-line flags, not through this file. Passing `--no-pager` (or requesting JSON output) overrides `pager` for that command and disables paging.

## User-level `config.toml`

### Location

`config.toml` sits beside `cli.toml` in the same OS user config directory (`~/.config/lore/config.toml` on a typical Linux setup), and holds settings that apply to every repository rather than to one. It is optional. Don't confuse it with the per-repository `config.toml` documented above, which lives in a repository's `.lore/` folder.

Lore rewrites this file when a command changes a setting in it, such as `lore service set-executable`. It keeps every key and table it doesn't know, such as a setting that a newer version of Lore added. It doesn't keep comments or the order of keys.

### `[service]` table

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `executable` | string | unset | Path of the `lore` executable to run as the [background service](lore-cli-commands.md#lore-service). |
| `use_automatically` | boolean | `false` | Whether commands are carried out by the service rather than in the process you ran. |
| `idle_connection_timeout` | integer (seconds) | `300` | Seconds the service keeps a connection to a remote open once no command is using it. |

**Set both to have commands carried out by the service.** With `use_automatically` on, every command goes to the service. A command that finds none running starts one from the named executable, and without one fails with exit code 32 rather than run in the process you ran. Turning the setting on without naming an executable makes Lore say so.

```toml
[service]
executable = "/opt/lore/1.9/bin/lore"
use_automatically = true
```

Set both with commands rather than by hand:

```bash
lore service set-executable /opt/lore/1.9/bin/lore
lore service set-use-automatically true
```

`lore service set-executable` with an empty path clears the setting. Commands that `use_automatically` sends to the service then still go to a service that's running, but no longer start one.

A command that `use_automatically` sends to the service starts one only from a named executable, because that decides which build serves the machine. Every program on the machine that links Lore follows `use_automatically`, so without a name the service would be whichever program relayed first — an editor's bundled plugin as much as the client you installed, and every client on the machine served by it thereafter. Requiring the name makes the version serving a machine something you chose and can read back, rather than an accident of ordering. This matters most where clients or plugins of different versions share a machine.

Lore resolves the executable to start in this order, and the order is stable — a client released later still reads this setting, which is what lets an existing installation be pointed at a specific build after the fact:

1. The `LORE_SERVICE_EXECUTABLE` environment variable, which overrides the setting for a single command. Use it for a build under test, not as a permanent choice.
2. `[service] executable` in this file.
3. The running program, when it is the `lore` client itself.

Step 3 applies in two cases. One is `lore service start`, which asks for a service outright and so needs no name. The other is a command that makes a [virtual instance](../how-to/use-virtual-instances-on-linux.md), or works in one whose service ended without taking its mount down, which only the service can carry out. A command that `use_automatically` sends to the service doesn't start one through step 3: that needs step 1 or 2. Step 3 applies to the `lore` client alone, so a program that links the library starts a service only from step 1 or 2.

If none of those resolve, starting a service fails and names both places one can be set. Running `lore service run` by hand always serves from the build you ran, whatever this setting says; the service reports on startup when that isn't the configured one.

`use_automatically` is what turns the service on and leaves it on. `LORE_USE_SERVICE` overrides it for a single command, and reads `0`, `false`, `no` and `off` as off — so `LORE_USE_SERVICE=0 lore status` runs in the process you ran even where the setting turns the service on. A blank value reads as unset and defers to the setting, as a blank `executable` does. A command it turns on starts a service only from an executable named in either of the first two places above.

`idle_connection_timeout` decides how long a connection outlives the commands that use it. A command to a remote the service already has a connection to reuses it, rather than connecting and authenticating again. Once no command has used a connection for this many seconds, the service closes it, and the server releases it. It closes within a minute after the timeout has passed, and the next command to that remote connects again. With `0`, a connection closes within a second or two after the last command using it finishes. A connection that a mount or a notification subscription holds stays open for as long as that holds it. The service reads the setting when it starts, and so does a program that runs the service through the C API.

```toml
[service]
idle_connection_timeout = 600
```

### `[service.swfs]` table

How the service mounts [SWFS](../glossary.md#swfs) instances, on Windows. Every key is optional, and none has a command: edit the file by hand. The service reads the table when it starts, so a change applies to every mount once the service restarts. An integer outside its range is brought to the nearest end of it, and the service logs a warning that names the key. A value of another type makes the file unreadable: the service starts, logs the parse error, and mounts none of the registered SWFS instances, until the file is corrected and the service restarted.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `mount_limit` | integer, 0 to 256 | `64` | The SWFS instances past which `lore clone` and `lore repository create` refuse another. A starting service mounts every registered SWFS instance, even past the limit, and logs a warning when they exceed it. |
| `num_write_threads` | integer, 1 to 64 | `2` | Threads each mount writes file data with. |
| `num_callback_threads` | integer, 0 to 64 | `64` | Threads each mount answers SWFS's reads and directory listings on. With `0` they share the write threads, and with `num_write_threads = 1` as well they run on the mount's one work thread, so a slow read holds up the whole mount. |
| `read_files` | boolean | `true` | Whether SWFS asks for the files it fetches ahead as batches, rather than a file at a time. |
| `prefetch_mode` | integer, 0 to 2 | `1` | When SWFS fetches a directory's small files ahead of their first read: `0` never, `1` when the first of them is read, `2` also when the directory is listed. |
| `prefetch_max_jobs` | integer, 0 to 64 | `64` | Directories whose files a mount fetches ahead at once. SWFS takes `0` as 16. |
| `prefetch_spread` | boolean | `true` | Whether, with `prefetch_mode = 1`, a first read in a second directory of one parent fetches the small files of every listed directory below that parent. |
| `driver_cache_mb` | integer, 0 to 65536 | `0` | The most memory the SWFS driver keeps of a mount's file data, in MiB. It is memory that cannot be paged out, taken at the mount's first read or write. With `0` SWFS sizes it from the machine's spare memory. A mount fails when this is more than half of the machine's physical memory. |
| `driver_cache_idle_minutes` | integer, 0 to 255 | `0` | Minutes the driver keeps that file data once nothing reads or writes the mount, after which it frees all of it. `255` keeps it for as long as the instance is mounted. With `0` the driver frees it after one minute. |
| `driver_listing_cache_mb` | integer, 0, or 256 to 65536 | `0` | The most memory the driver keeps of a mount's directory listings, in MiB. It is memory that cannot be paged out, taken as directories are listed and given back as they go unused. With `0` it is 1024, which holds about a million files and directories: a tree with more is listed from the service again each time something walks it. |
| `driver_listing_idle_seconds` | integer, 0, or 5 to 86400 | `0` | Seconds the driver keeps the listing of a directory nobody has open after its last use. With `0` it is 300. |
| `mapped_write_notify_ms` | integer, 0 to 4294967295 | `0` | Milliseconds between the reports Lore gets of a file's writes through a memory-mapped view, as a linker makes them. SWFS takes a value below 1000 as 1000. With `0` Lore is told of the file's first write since the last operation and not of the mapped writes after it, which don't move the file's write time. Needs `EpicVFS` 0.49.1. |

Each mount keeps its threads and memory in the service whether or not it is in use, so `mount_limit` multiplies the thread counts: 66 threads a mount and 4,224 in all by default, and up to 128 a mount and 32,768 in all at the top of every range. The SWFS driver attaches 256 mounts across the whole machine, and a mount past that fails with an error that says the driver has no room, so leave room below 256 for other programs that mount through the driver.

The driver's caches are each mount's own too, and nothing limits their sum: with `driver_cache_mb = 8192`, four mounts that are read from hold up to 32 GiB that the machine cannot page out, and with `driver_cache_idle_minutes = 255` they hold it until they are unmounted. A negative value for one of the five driver keys is taken as `0`. An `EpicVFS` driver that predates a key ignores it.

```toml
[service.swfs]
mount_limit = 16
num_callback_threads = 16
```

Where the external directories of virtual instances live isn't a `config.toml` key. Lore records it in `external-root` in its global data directory, and changes it only through [`lore service set-external-directory`](lore-cli-commands.md#lore-service-set-external-directory), which moves them, or with `--adopt` or `--abandon` points the setting at another external root. See [Move the external directories of virtual instances](../how-to/move-the-external-directories-of-virtual-instances.md).

### `[auth]` table

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `store` | `secure` or `fallback` | `secure` | Where the token store's encryption key is kept: `secure` for the operating system's secure store, `fallback` for a file beside the token store, which the store writes for its owner alone to read (on Unix, mode 0600; on Windows, an access list of its own granting its owner). Any other value is an error. `fallback` suits machines where nothing can answer a secure-store prompt, such as build agents, and binaries rebuilt with a new signature, which the secure store treats as new applications. |
| `path` | string | unset | Directory holding the token store, in place of the per-user default. A relative path is relative to the directory that holds `config.toml`, whatever directory you run a command from. |

`LORE_AUTH_STORE` and `LORE_AUTH_PATH` override them for a single command. `LORE_AUTH_STORE` takes the same two values, and a blank variable counts as unset. A command carried out by the service uses the choice of the process you ran, and the secure store where that process made none.

Only the `lore` command applies `[auth]`. A program that links the Lore library uses the two variables alone.

A token store directory holds the logins of one key, so `fallback` needs a directory of its own, from `path` or `LORE_AUTH_PATH`: without one, a command stops with an error rather than replacing the key of the default token store, which programs using the secure store share. Changing `store` for a directory can lose its logins: going to `fallback`, they're reset, and going to `secure`, those the secure store's key didn't seal can't be opened.

A user-level `config.toml` that can't be read, isn't TOML, or holds an `[auth]` table that doesn't parse stops every `lore` command with an error naming the file. Other tables don't affect it.

### Giving a run its own service

| Variable | Effect |
| --- | --- |
| `LORE_SERVICE_SOCKET` | Names the socket a service listens on. Processes sharing a value share a service; processes with different values get one each. |

Every service belonging to a user answers on the same socket by default, which is what makes one service serve every command that user runs. It is also why a test suite, or a second checkout, would otherwise take over the service already running: stopping and starting one affects whatever else was using it.

Set `LORE_SERVICE_SOCKET` to give a group of processes a service of their own. The value names a single file, not a path — anything containing a path separator is refused in favour of the default rather than honoured, since the socket's directory is chosen for being private to your user and a path could move it somewhere with weaker permissions.

```bash
export LORE_SERVICE_SOCKET=lore_service-my-checkout
```

The Python test suite sets this per run, so running it leaves a service you have running alone.

## Environment variables

`LORE_SERVICE_EXECUTABLE`, `LORE_USE_SERVICE` and `LORE_SERVICE_SOCKET` choose the Lore service that carries out commands; the [`[service]` table](#service-table) and [Giving a run its own service](#giving-a-run-its-own-service) describe them. The variables below decide how a process reaches its remote, how its gRPC connections close, how many QUIC storage commands it holds queued or in flight, how much fragment data it holds in memory, and whether a `lore` command writes its log file.

| Variable | Effect |
| --- | --- |
| `LORE_UDS_SOCKET` | Names the socket of a machine server. Every gRPC channel the process opens goes through it, and a `lore-unix` remote requires it. |
| `LORE_TCP_ZERO_LINGER` | Ends the TCP connections of the process's gRPC channels with a reset when set to `1`, or `true` in any letter case, so their ports aren't left in `TIME_WAIT`. For test machines, not production. |
| `LORE_QUIC_CONGESTION_ALGORITHM` | Names the congestion controller a QUIC storage connection runs when the process establishes it, as the CLI or a program using the storage API does: `bbr`, the default, or `cubic`. |
| `LORE_QUIC_INFLIGHT_COMMAND_LIMIT` | Sets the most commands one QUIC storage connection of the process holds queued or in flight. 10000 by default. |
| `LORE_FRAGMENT_BUDGET_MIB` | Sets, in MiB, the process's fragment budget: how much fragment data it holds in memory at once across its writes, its streamed reads and its reads into a file. 1024 by default. |
| `LORE_LOG_FILE` | Turns off the log file a `lore` command writes, with `0`, `false`, `no` or `off`, as the global `--no-log-file` option does. |

`LORE_UDS_SOCKET` holds the absolute path of a socket a machine server listens on, typically one bind-mounted into a container (see [Container sockets](lore-server-config.md#container-sockets)). With it set, every gRPC channel the process opens, the authentication service's included, connects through the socket in plaintext and keeps the host it would have dialed as the request's authority, which the machine server forwards the request by. A `lore-unix` remote also sends its storage requests through the socket, over one storage connection per process. The process sizes its network threads for that one connection. OIDC login requests, which are HTTP, still go to the network.

- A `lore-unix` remote without the variable fails with an error that names it. An empty value reads as unset.
- The process uses the path as given, so a relative path resolves against the working directory of each process that connects.
- A process with the variable set reaches over gRPC only the hosts the machine server forwards to. It can use a remote of another scheme as well only if the machine server forwards that remote's host and the process has network access for the remote's QUIC storage, which it reaches over one storage connection. In a container with no network, as usual, only `lore-unix` remotes work.
- Each process reads the variable once, from its own environment. The relay does not pass it to the Lore service, so set it for the service as well.
- A Lore server refuses to start with the variable set in its own environment, since the variable would send the server's own gRPC into a socket (see [Container sockets](lore-server-config.md#container-sockets)).

`LORE_TCP_ZERO_LINGER` is for a test machine whose clients open many short-lived connections to a server on the same machine, such as a test suite that runs thousands of `lore` commands. Each command's process opens gRPC connections of its own, and the side that closes a TCP connection first holds its port in `TIME_WAIT` for a while afterward: two minutes on Windows. With enough commands a minute, the machine runs out of ports for new connections. With the variable set, the process sets `SO_LINGER` to zero on the TCP connection of each gRPC channel it opens, so closing the connection ends it with a reset (RST) and no FIN, which frees the port at once.

- `1`, or `true` in any letter case, turns it on. Unset, blank or any other value leaves the connections to close as usual.
- A reset discards data the connection hasn't sent yet, and the server reads the end of the connection as an error. Don't set it for production use.
- The process's connect timeout for a gRPC connection, 5 seconds, then bounds the name lookup, the TCP connect and the TLS handshake together, rather than the TCP connect alone.
- It changes only the TCP connections of gRPC channels. QUIC storage connections use UDP and leave no port in `TIME_WAIT`. A process that names a socket in `LORE_UDS_SOCKET` connects its gRPC channels through the socket, and the variable changes nothing there.
- Each process reads the variable once, from its own environment. The relay does not pass it to the Lore service, so set it for the service as well.
- A Lore server reads it for the gRPC connections its `remote` store opens, to its upstream and to the authentication service it names. Its other gRPC connections close as usual.

`LORE_QUIC_CONGESTION_ALGORITHM` decides how the process paces what it sends on its QUIC storage connections, which is the data of a put; the data of a get is paced by the server, as its endpoint's `congestion_algorithm` sets (see [QUIC endpoints](lore-server-config.md#quic-endpoints)). BBR paces at its estimate of the path's bandwidth, which packet loss alone doesn't lower. Cubic shrinks its window when it detects loss, which suits a path that drops datagrams under load, such as a full socket buffer on the way, where BBR retransmits what is dropped and so sends more bytes than the data holds.

- Unset or blank, the process uses BBR. Any value other than `bbr` or `cubic` makes each connection the process establishes fail with an error naming the variable.
- A connection already established is reused as it is.
- Each process reads the variable once, from its own environment, the first time it establishes a storage connection. The relay does not pass it to the Lore service, so set it for the service as well.
- A Lore server doesn't read it. The connections a `remote` store establishes to its upstream run the controller its `congestion_algorithm` key names (see [Remote store mode](lore-server-config.md#remote-store-mode)).

`LORE_QUIC_INFLIGHT_COMMAND_LIMIT` bounds the commands each QUIC storage connection of the process holds queued or in flight: a command past the limit waits until an earlier one on the connection is answered. It is the trade-off between memory and throughput. A larger limit lets one connection keep the server busy with more commands at once, and holds more of them in the process's memory while they wait for the server, which a server applying back pressure leaves queued. A smaller one holds less memory, and one connection keeps the server less busy. It doesn't change gRPC storage.

- Unset or blank, the limit is 10000. A value of 0 is raised to 1, a value above the most a connection can count, 2305843009213693951 on a 64-bit system, is lowered to that, and a value that isn't a whole number, such as a negative one, leaves the default in place. Each of these three logs a warning.
- Each process reads the variable once, from its own environment, the first time it creates a QUIC storage connection, and the limit applies to every QUIC storage connection the process creates. The storage connection of a `lore-unix` remote doesn't follow it. The relay does not pass it to the Lore service, so set it for the service as well.
- A Lore server reads it too: the connections a `remote` store establishes to its upstream follow it. The connections of a replicated store don't.

`LORE_FRAGMENT_BUDGET_MIB` bounds the fragments a process has fetched and not yet written: each fragment of a file a read writes holds its share of the budget from before it is fetched until its write ends. A read that returns content in memory isn't bounded by it.

For a clone that writes past the file cache ([`direct_write` on Windows](#direct_write-on-windows)), the budget is the trade-off between throughput and memory. Such a clone writes a large file's fragments as they arrive, and a fragment waiting for its write holds its share meanwhile. The part of a fragment, under one sector, that waits for the fragment or hole it shares a sector with is copied and holds none, at most two sectors for each fragment fetched and not yet written, so no budget is too small for the clone to finish. A larger budget lets the clone fetch more fragments at once, so it finishes sooner and holds more memory in fragment buffers. A smaller one holds less memory, and the clone is slower. The measurement in [`direct_write` on Windows](#direct_write-on-windows) is at the default budget.

- Unset or blank, the budget is 1024 MiB. A value below 4 is raised to 4, a value above 524287 is lowered to 524287, and a value that isn't a whole number, such as a negative one, leaves the default in place. Each of these three logs a warning.
- Each process reads the variable once, the first time it needs the budget, and the budget is shared by every command the process runs. A command the Lore service runs uses the service's own budget, set from the environment the service started in.

`LORE_LOG_FILE` decides whether a `lore` command writes its log file: the lines it logs at debug level and above, appended to `lore.log`, which rotates daily, in the directory that `lore logfile info` prints. The global `--no-log-file` option turns the file off for one command, whatever the variable says.

- Unset, blank or any other value, the command writes the file. `0`, `false`, `no` and `off`, in upper or lower case, turn it off.
- What the command prints, `--log-level` and `--debug` included, stays the same. A command other than `lore service run` that writes no log file also skips formatting the lines below its level.
- Each `lore` process reads the variable once, when it starts. A command passes neither the variable nor the option to a running Lore service, which writes the lines of the commands it carries out to its log file, if it has one. A service that a command starts takes the variable from that command's environment, but not the option: to start one without the file, set the variable, or run `lore service run --no-log-file`.
- A program that links the Lore library sets up its log file with `lore_log_configure`. Neither applies to it.

## Examples

### Minimal `config.toml`

A repository config with just a remote URL and an identity:

```toml
remote_url = "lore://127.0.0.1:41337/my-project"
identity = "alex@example.com"
```

### Cap the local store size

Override the `[store]` defaults to give this repository a larger local immutable store and a longer eviction delay:

```toml
remote_url = "lore://127.0.0.1:41337/my-project"
identity = "alex@example.com"

[store]
max_size = 53687091200    # 50 GiB
max_capacity = 10000000   # fragments
eviction_delay = 60
```

A repository created by `lore repository create` or `lore clone` already has every `[store]` field but `verify_write` and `cache_payloads` populated at its written default, so you edit values that are already present. The `[store]` example above is shown trimmed for clarity.

### Use a shared store

Point this working tree at a shared store at a specific path:

```toml
remote_url = "lore://127.0.0.1:41337/my-project"
identity = "alex@example.com"

[shared_store_to_use]
use_shared_store = true
shared_store_path = "/srv/lore/shared-store"
```

### Set a custom pager in `cli.toml`

Use a different pager for all `lore` commands:

```toml
pager = "bat --paging=always"
```

## See also

- [Lore Server configuration reference](lore-server-config.md) — the `loreserver` daemon's settings, distinct from the client config on this page.
- [Quickstart](../tutorials/quickstart.md) — clone, stage, commit, and push your first revision, and set up a shared store.
- [Run parallel instances over a shared store](../how-to/run-parallel-instances-over-a-shared-store.md) — keep many working trees over one shared store, and move, prune, and remove them.
- [Lore CLI command reference](lore-cli-commands.md) — the `lore clone`, `lore repository create`, and `lore shared-store` flags that write these files.
