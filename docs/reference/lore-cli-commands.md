# Lore CLI command reference

The `lore` command-line client drives every local and remote Lore operation: creating and cloning repositories, staging
and committing revisions, branching, merging, and syncing with a Lore Server. This page catalogs every `lore` command
and subcommand, with its arguments and flags.

This page documents the command surface only. For a guided first run, see the [Quickstart](../tutorials/quickstart.md);
to install the client, see [Install the Lore CLI](../how-to/install-lore-cli.md).

This page is generated from `lore --markdown-help` (CLI `0.10.1-nightly+1281`). Everything below the marker is
generated — change the CLI, not this section. To regenerate in place (preserving this header), run from the repository
root:

```bash
printf '%s\n' "$( { sed '/^<!-- BEGIN generated/q' docs/reference/lore-cli-commands.md; lore --markdown-help | tail -n +4; } )" > docs/reference/.cli.tmp && mv docs/reference/.cli.tmp docs/reference/lore-cli-commands.md
```

`clap-markdown` ends its output with a blank line, which the quoted expansion strips. A subcommand carrying no help text
renders as a trailing separator, which the whitespace hook rejects — write the help text rather than trimming the line.

<!-- BEGIN generated: lore --markdown-help -->

**Command Overview:**

* [`lore`↴](#lore)
* [`lore repository`↴](#lore-repository)
* [`lore repository status`↴](#lore-repository-status)
* [`lore repository info`↴](#lore-repository-info)
* [`lore repository list`↴](#lore-repository-list)
* [`lore repository create`↴](#lore-repository-create)
* [`lore repository clone`↴](#lore-repository-clone)
* [`lore repository prefetch`↴](#lore-repository-prefetch)
* [`lore repository delete`↴](#lore-repository-delete)
* [`lore repository rename`↴](#lore-repository-rename)
* [`lore repository verify`↴](#lore-repository-verify)
* [`lore repository verify state`↴](#lore-repository-verify-state)
* [`lore repository verify fragment`↴](#lore-repository-verify-fragment)
* [`lore repository dump`↴](#lore-repository-dump)
* [`lore repository gc`↴](#lore-repository-gc)
* [`lore repository store`↴](#lore-repository-store)
* [`lore repository store immutable`↴](#lore-repository-store-immutable)
* [`lore repository store immutable query`↴](#lore-repository-store-immutable-query)
* [`lore repository metadata`↴](#lore-repository-metadata)
* [`lore repository metadata get`↴](#lore-repository-metadata-get)
* [`lore repository metadata set`↴](#lore-repository-metadata-set)
* [`lore repository metadata clear`↴](#lore-repository-metadata-clear)
* [`lore repository instance`↴](#lore-repository-instance)
* [`lore repository instance list`↴](#lore-repository-instance-list)
* [`lore repository instance prune`↴](#lore-repository-instance-prune)
* [`lore repository instance delete`↴](#lore-repository-instance-delete)
* [`lore repository instance move`↴](#lore-repository-instance-move)
* [`lore repository instance clone`↴](#lore-repository-instance-clone)
* [`lore repository config`↴](#lore-repository-config)
* [`lore repository config get`↴](#lore-repository-config-get)
* [`lore repository update-path`↴](#lore-repository-update-path)
* [`lore branch`↴](#lore-branch)
* [`lore branch list`↴](#lore-branch-list)
* [`lore branch info`↴](#lore-branch-info)
* [`lore branch create`↴](#lore-branch-create)
* [`lore branch switch`↴](#lore-branch-switch)
* [`lore branch push`↴](#lore-branch-push)
* [`lore branch merge`↴](#lore-branch-merge)
* [`lore branch merge unresolve`↴](#lore-branch-merge-unresolve)
* [`lore branch merge into`↴](#lore-branch-merge-into)
* [`lore branch merge start`↴](#lore-branch-merge-start)
* [`lore branch merge restart`↴](#lore-branch-merge-restart)
* [`lore branch merge resolve`↴](#lore-branch-merge-resolve)
* [`lore branch merge resolve mine`↴](#lore-branch-merge-resolve-mine)
* [`lore branch merge resolve theirs`↴](#lore-branch-merge-resolve-theirs)
* [`lore branch merge abort`↴](#lore-branch-merge-abort)
* [`lore branch merge conflicts`↴](#lore-branch-merge-conflicts)
* [`lore branch merge conflicts list`↴](#lore-branch-merge-conflicts-list)
* [`lore branch diff`↴](#lore-branch-diff)
* [`lore branch archive`↴](#lore-branch-archive)
* [`lore branch reset`↴](#lore-branch-reset)
* [`lore branch protect`↴](#lore-branch-protect)
* [`lore branch unprotect`↴](#lore-branch-unprotect)
* [`lore branch latest`↴](#lore-branch-latest)
* [`lore branch latest list`↴](#lore-branch-latest-list)
* [`lore branch metadata`↴](#lore-branch-metadata)
* [`lore branch metadata get`↴](#lore-branch-metadata-get)
* [`lore branch metadata set`↴](#lore-branch-metadata-set)
* [`lore branch metadata clear`↴](#lore-branch-metadata-clear)
* [`lore revision`↴](#lore-revision)
* [`lore revision history`↴](#lore-revision-history)
* [`lore revision info`↴](#lore-revision-info)
* [`lore revision commit`↴](#lore-revision-commit)
* [`lore revision amend`↴](#lore-revision-amend)
* [`lore revision sync`↴](#lore-revision-sync)
* [`lore revision bisect`↴](#lore-revision-bisect)
* [`lore revision diff`↴](#lore-revision-diff)
* [`lore revision find`↴](#lore-revision-find)
* [`lore revision find metadata`↴](#lore-revision-find-metadata)
* [`lore revision find number`↴](#lore-revision-find-number)
* [`lore revision restore`↴](#lore-revision-restore)
* [`lore revision cherry-pick`↴](#lore-revision-cherry-pick)
* [`lore revision cherry-pick unresolve`↴](#lore-revision-cherry-pick-unresolve)
* [`lore revision cherry-pick restart`↴](#lore-revision-cherry-pick-restart)
* [`lore revision cherry-pick resolve`↴](#lore-revision-cherry-pick-resolve)
* [`lore revision cherry-pick resolve mine`↴](#lore-revision-cherry-pick-resolve-mine)
* [`lore revision cherry-pick resolve theirs`↴](#lore-revision-cherry-pick-resolve-theirs)
* [`lore revision cherry-pick abort`↴](#lore-revision-cherry-pick-abort)
* [`lore revision revert`↴](#lore-revision-revert)
* [`lore revision revert unresolve`↴](#lore-revision-revert-unresolve)
* [`lore revision revert restart`↴](#lore-revision-revert-restart)
* [`lore revision revert resolve`↴](#lore-revision-revert-resolve)
* [`lore revision revert resolve mine`↴](#lore-revision-revert-resolve-mine)
* [`lore revision revert resolve theirs`↴](#lore-revision-revert-resolve-theirs)
* [`lore revision revert abort`↴](#lore-revision-revert-abort)
* [`lore revision metadata`↴](#lore-revision-metadata)
* [`lore revision metadata clear`↴](#lore-revision-metadata-clear)
* [`lore revision metadata get`↴](#lore-revision-metadata-get)
* [`lore revision metadata set`↴](#lore-revision-metadata-set)
* [`lore file`↴](#lore-file)
* [`lore file info`↴](#lore-file-info)
* [`lore file metadata`↴](#lore-file-metadata)
* [`lore file metadata clear`↴](#lore-file-metadata-clear)
* [`lore file metadata get`↴](#lore-file-metadata-get)
* [`lore file metadata set`↴](#lore-file-metadata-set)
* [`lore file dependency`↴](#lore-file-dependency)
* [`lore file dependency add`↴](#lore-file-dependency-add)
* [`lore file dependency remove`↴](#lore-file-dependency-remove)
* [`lore file dependency list`↴](#lore-file-dependency-list)
* [`lore file unmergeable`↴](#lore-file-unmergeable)
* [`lore file unmergeable set`↴](#lore-file-unmergeable-set)
* [`lore file unmergeable clear`↴](#lore-file-unmergeable-clear)
* [`lore file unmergeable auto`↴](#lore-file-unmergeable-auto)
* [`lore file unmergeable show`↴](#lore-file-unmergeable-show)
* [`lore file stage`↴](#lore-file-stage)
* [`lore file stage move`↴](#lore-file-stage-move)
* [`lore file stage merge`↴](#lore-file-stage-merge)
* [`lore file dirty`↴](#lore-file-dirty)
* [`lore file dirty move`↴](#lore-file-dirty-move)
* [`lore file dirty copy`↴](#lore-file-dirty-copy)
* [`lore file unstage`↴](#lore-file-unstage)
* [`lore file reset`↴](#lore-file-reset)
* [`lore file obliterate`↴](#lore-file-obliterate)
* [`lore file history`↴](#lore-file-history)
* [`lore file audit`↴](#lore-file-audit)
* [`lore file diff`↴](#lore-file-diff)
* [`lore file write`↴](#lore-file-write)
* [`lore file hash`↴](#lore-file-hash)
* [`lore auth`↴](#lore-auth)
* [`lore auth login`↴](#lore-auth-login)
* [`lore auth info`↴](#lore-auth-info)
* [`lore auth list`↴](#lore-auth-list)
* [`lore auth logout`↴](#lore-auth-logout)
* [`lore auth clear`↴](#lore-auth-clear)
* [`lore layer`↴](#lore-layer)
* [`lore layer add`↴](#lore-layer-add)
* [`lore layer remove`↴](#lore-layer-remove)
* [`lore layer list`↴](#lore-layer-list)
* [`lore logfile`↴](#lore-logfile)
* [`lore logfile info`↴](#lore-logfile-info)
* [`lore login`↴](#lore-login)
* [`lore link`↴](#lore-link)
* [`lore link add`↴](#lore-link-add)
* [`lore link remove`↴](#lore-link-remove)
* [`lore link update`↴](#lore-link-update)
* [`lore link list`↴](#lore-link-list)
* [`lore link info`↴](#lore-link-info)
* [`lore status`↴](#lore-status)
* [`lore clone`↴](#lore-clone)
* [`lore stage`↴](#lore-stage)
* [`lore stage move`↴](#lore-stage-move)
* [`lore stage merge`↴](#lore-stage-merge)
* [`lore dirty`↴](#lore-dirty)
* [`lore dirty move`↴](#lore-dirty-move)
* [`lore dirty copy`↴](#lore-dirty-copy)
* [`lore unstage`↴](#lore-unstage)
* [`lore reset`↴](#lore-reset)
* [`lore diff`↴](#lore-diff)
* [`lore history`↴](#lore-history)
* [`lore commit`↴](#lore-commit)
* [`lore sync`↴](#lore-sync)
* [`lore push`↴](#lore-push)
* [`lore lock`↴](#lore-lock)
* [`lore lock acquire`↴](#lore-lock-acquire)
* [`lore lock status`↴](#lore-lock-status)
* [`lore lock query`↴](#lore-lock-query)
* [`lore lock release`↴](#lore-lock-release)
* [`lore lock renew`↴](#lore-lock-renew)
* [`lore scope`↴](#lore-scope)
* [`lore scope create`↴](#lore-scope-create)
* [`lore scope info`↴](#lore-scope-info)
* [`lore scope rename`↴](#lore-scope-rename)
* [`lore scope archive`↴](#lore-scope-archive)
* [`lore scope purge`↴](#lore-scope-purge)
* [`lore service`↴](#lore-service)
* [`lore service run`↴](#lore-service-run)
* [`lore service start`↴](#lore-service-start)
* [`lore service stop`↴](#lore-service-stop)
* [`lore service status`↴](#lore-service-status)
* [`lore service set-executable`↴](#lore-service-set-executable)
* [`lore service set-use-automatically`↴](#lore-service-set-use-automatically)
* [`lore service set-external-directory`↴](#lore-service-set-external-directory)
* [`lore notification`↴](#lore-notification)
* [`lore notification subscribe`↴](#lore-notification-subscribe)
* [`lore completions`↴](#lore-completions)
* [`lore shared-store`↴](#lore-shared-store)
* [`lore shared-store create`↴](#lore-shared-store-create)
* [`lore shared-store info`↴](#lore-shared-store-info)
* [`lore shared-store list`↴](#lore-shared-store-list)
* [`lore shared-store set-use-automatically`↴](#lore-shared-store-set-use-automatically)

## `lore`

**Usage:** `lore [OPTIONS] [COMMAND]`

###### **Subcommands:**

* `repository` — Repository commands
* `branch` — Branch commands
* `revision` — Revision commands
* `file` — File commands
* `auth` — Authentication commands
* `layer` — Layer commands
* `logfile` — Logfile commands
* `login` — Authenticate the CLI
* `link` — Link commands
* `status` — Show current repository status
* `clone` — Clone a remote repository into the given path
* `stage` — Stage changes for commit
* `dirty` — Mark files as dirty so they show up in `lore status` and get picked up by `lore stage` (no content is read or staged)
* `unstage` — Unstage changes to a file or directory
* `reset` — Reset changes to a file or directory
* `diff` — Show differences between two revisions of a file
* `history` — List revisions of a repository
* `commit` — Commit the staged revision
* `sync` — Synchronize to a repository state
* `push` — Push commits to remote
* `lock` — Lock file
* `scope` — Manage the scopes of the repository
* `service` — Manage the repository in a service process
* `notification` — Notifications
* `completions` — Generate terminal autocompletions
* `shared-store` — Manage the shared store

###### **Options:**

* `--repository <path>` — Use given path as repository path
* `--log-level <level>` — Set the logging level
* `-d`, `--debug` — Enable debug output
* `--no-log-file` — Write no log file. `LORE_LOG_FILE` set to `0`, `false`, `no` or `off` does the same
* `-f`, `--force` — Force the operation if possible
* `--dry-run` — Dry run mode, only report what would have been changed and perform no changes, locally or on the remote
* `-j`, `--json` — Write the command's events as JSON instead of formatted text: one object per line, with the event's name in `tagName` and its fields in `data`. Turns off pagination. `lore completions` and `lore logfile info` always write text
* `-P`, `--no-pager` — Disable pagination
* `--offline` — Force offline mode
* `--no-block` — Fail at once with exit code 55 where opening the instance would wait for another command or process using it; retry later. Once the instance is open, the command runs as without it
* `--remote` — Use remote data
* `--local` — Use local data
* `--identity <IDENTITY>` — Use given identity
* `--identity-token <token>` — Use given authentication token instead of one from the secure store. Acts as the identity the token was issued to. Read from `LORE_IDENTITY_TOKEN` when omitted. Unsafe: a value given here is visible to other users in the process table and is kept in the shell history
* `--access-token <token>` — Use given authorization token instead of exchanging one with the authentication service. Read from `LORE_ACCESS_TOKEN` when omitted. Unsafe: a value given here is visible to other users in the process table and is kept in the shell history
* `--max-connections <MAX_CONNECTIONS>` — Set the number of parallel storage connections (default 1, at most 10; always 1 when `LORE_UDS_SOCKET` names a socket)
* `--file-count-limit <count>` — Set maximum number of parallel files opened
* `--file-size-limit <size>` — Set maximum total size in bytes of parallel files opened
* `--compress-limit <count>` — Set maximum number of parallel compress operations
* `--search-limit <SEARCH_LIMIT>` — Set maximum number of revisions to search when matching or finding revisions
* `--search-nearest` — Set to search for nearest match when matching revisions
* `--no-gc` — Prevent automatic incremental garbage collection for this command; it otherwise runs in the background on writes. `lore repository gc` always runs a full pass regardless
* `--no-background-flush` — Leave the local stores' background index writes, eviction's included, until the command ends. In the Lore service, the background writes of every other command on the same store wait as well
* `--sync-data` — Force sync data to storage media during flush
* `--fast-flush` — Have the command's flushes write the local stores' index in place rather than replacing each of its files through a temporary file. Faster where creating files is slow, but if the process stops or a write fails while a file is being written, the store drops every entry that file held, including those of revisions and branches not yet pushed
* `--cache` — Cache fragment payloads fetched from remote in the local store
* `--trust-remote` — Trust the remote as part of this machine's infrastructure: data fetched from it is not hash verified. For machines where performance comes first, such as a build server streaming from a server in its own backend
* `--non-interactive` — Disable interactive prompts (e.g., per-link commit messages)
* `--stats <level>` — Report what the operation cost: `--stats` for totals, `--stats=2` to add per-fragment detail

  Default value: `0`
* `--event-interval <milliseconds>` — How often to emit progress events, in milliseconds



## `lore repository`

Repository commands

**Usage:** `lore repository <COMMAND>`

###### **Subcommands:**

* `status` — Show current repository status
* `info` — Get info about a repository
* `list` — List repositories
* `create` — Create a repository in the given directory
* `clone` — Clone a remote repository into the given path
* `prefetch` — Fetch a revision's tree and file content into a local store ahead of demand
* `delete` — Delete a repository
* `rename` — Rename a repository
* `verify` — Verify repository state consistency
* `dump` — Dump repository state information
* `gc` — Run a full garbage collection pass on the local repository store
* `store` — Access the repository data store
* `metadata` — Repository metadata operations
* `instance` — Instance management
* `config` — Read a configuration value
* `update-path` — Update the stored path for this instance



## `lore repository status`

Show current repository status.

Reports the staged revision (if any) and the files currently marked dirty. No filesystem walk runs by default — pass `--scan` to walk the filesystem and refresh dirty flags. See `lore status --help` (top-level alias) for the full workflow.

**Usage:** `lore repository status [OPTIONS] [PATH]...`

###### **Arguments:**

* `<PATH>` — Optional paths in repository

###### **Options:**

* `--scan` — Walk the filesystem under the given paths and reconcile every file against the current revision.

   Detected modifications, adds, and deletes are marked dirty; stale dirty flags are cleared. The refreshed flags are persisted in the staged state so subsequent `lore stage` and `lore status` calls see an accurate picture without rescanning.

   Without `--scan`, status reports only what is currently tracked: the staged revision (if any) plus files already marked dirty. Mark files individually with `lore dirty` for targeted updates, or pass `--scan` here for bulk reconciliation.
* `--check-dirty` — Verify already-dirty files against the filesystem without a full scan.

   Each file currently marked dirty is re-checked: one whose on-disk content still matches the tracked revision (same size, and same content when the modification time differs) has its dirty flag cleared and is dropped from the report, unless it is also staged. Adds, moves, copies, and deletes are always reported. The refreshed flags are persisted, so this requires write access.
* `--reset` — Drop the existing staged anchor before computing status. Combine with --scan to scan from a clean slate
* `--revision-only` — Only show revision info, skip all diffs
* `--count` — Count directories and files (staged state if present, else current revision; view-filtered)
* `--targets <file>` — Path to a targets file. Relative entries are resolved from the directory containing the targets file



## `lore repository info`

Get info about a repository

Shows the repository's name, ID, description, remote URL, default branch, creator and creation time, and, inside an instance, the instance's ID. It also shows the enforcement the repository sets for each axis of its lock policy, `strict` or `advisory`: the lock axis (repository metadata key `lock-enforcement`) and the chain axis (`chain-enforcement`). A repository that sets neither key is strict on both.

**Usage:** `lore repository info [url]`

###### **Arguments:**

* `<url>` — URL of repository



## `lore repository list`

List repositories

**Usage:** `lore repository list <url>`

###### **Arguments:**

* `<url>` — URL of remote



## `lore repository create`

Create a repository in the given directory

**Usage:** `lore repository create [OPTIONS] [url]`

###### **Arguments:**

* `<url>` — URL of repository. With --offline this is the repository name instead, and may be omitted to name it after the current directory

###### **Options:**

* `--description <description>` — Optional description of repository
* `--id <id>` — Optional ID of repository
* `--vfs <VFS>` — Virtual File System type. When not 'none', creates a VFS as the repository directory, over a shared store as if --use-shared-store were given

  Default value: `none`

  Possible values:
  - `none`:
    No virtual file system; files are materialized directly on disk
  - `default`:
    Use whichever VFS system is preferred based on the user's system
  - `swfs`:
    Use Epic's Split Write File System as the Virtual File System. An SWFS instance keeps its content in the shared store of its remote. Creating the instance makes that store if it doesn't exist
  - `fuse`:
    A writable virtual instance: a Linux FUSE mount served by the Lore service

* `--use-shared-store` — Use the shared store rather than create a local immutable store. A VFS always does
* `--shared-store-path <SHARED_STORE_PATH>` — Use this path rather than the system default as the shared store location



## `lore repository clone`

Clone a remote repository into the given path

Cloning needs the remote, so `--offline` does not keep it from connecting: it prepares the new instance for working offline instead. With it, as with `--cache`, cloning into an instance that writes its files caches every file metadata block of the cloned revision, which staging and committing write to, so both work without the remote, and fails if it cannot. A bare or virtual instance writes no files and reads them from the remote when a command needs them.

**Usage:** `lore repository clone [OPTIONS] <url> [path]`

###### **Arguments:**

* `<url>` — URL of repository
* `<path>` — Path to clone into

###### **Options:**

* `--view <view>` — Optional client side view filter file
* `--revision <revision>` — Optional revision to sync
* `--branch <branch>` — Optional branch to sync (shorthand for a full revision specifier)
* `--bare` — Clone without files, only fetch latest revision tree. Don't commit after merging, reverting or cherry-picking in such an instance: the commit can delete a directory the instance never had on disk, with everything in it
* `--direct-file-write` — On Windows, write files past the file cache. A clone writes every file directly, with no temporary file, with or without this option. Applies to this clone only: the new instance's `[file] direct_write` setting is left as it is, and later commands follow that setting
* `--vfs <VFS>` — Virtual File System type. When not 'none', creates a VFS as the repository directory, over a shared store as if --use-shared-store were given

  Default value: `none`

  Possible values:
  - `none`:
    No virtual file system; files are materialized directly on disk
  - `default`:
    Use whichever VFS system is preferred based on the user's system
  - `swfs`:
    Use Epic's Split Write File System as the Virtual File System. An SWFS instance keeps its content in the shared store of its remote. Creating the instance makes that store if it doesn't exist
  - `fuse`:
    A writable virtual instance: a Linux FUSE mount served by the Lore service

* `--layer <repository>` — Layer to add
* `--layer-metadata <key>` — Metadata key to link layer revisions with
* `--prefetch <file>` — Access recording whose paths a virtual instance warms in the background (one path per line, directories ending with `/`)
* `--use-shared-store` — Use the shared store rather than create a local immutable store. A VFS always does
* `--shared-store-path <SHARED_STORE_PATH>` — Use this path rather than the system default as the shared store location
* `--no-tracking` — Clone without local repository tracking (memory-only stores)
* `--root-file <path>` — Root files for dependency-based selective cloning (only clone these files and their dependencies). A root file inside a link is skipped. Don't commit after merging, reverting or cherry-picking in such an instance: the commit can delete a directory the instance never had on disk, with everything in it
* `--dependency-tag <tag>` — Tags to filter dependencies by during dependency-based cloning
* `--dependency-recursive` — Follow transitive dependencies recursively during dependency-based cloning
* `--dependency-depth-limit <depth>` — Maximum dependency traversal depth (0 means unlimited)

  Default value: `0`
* `--max-capacity <fragments>` — Fragments the new instance's store holds before eviction removes some, defaults to 2000000. The periodic eviction pass treats a value below 1048576 as 1048576. Ignored over a shared store and with --no-tracking
* `--max-size <bytes>` — Bytes the new instance's store holds before compaction reclaims space, defaults to 10 GiB. Ignored over a shared store and with --no-tracking



## `lore repository prefetch`

Fetch a revision's tree and file content into a local store ahead of demand

Fetches into the store of the repository instance the command runs in, or with `--url`, into the shared store for that remote URL, which is created if it does not exist. The command returns when the prefetch ends. It fetches the paths a prefetch file names, or with `--all`, the content of every file of the revision. Either way it fetches what the revision's links mount. Inside an instance it keeps to the instance's view filter, and `--all` also fetches what the instance's layers mount. A prefetch file's path below a layer is fetched only in an SWFS instance that serves the revision, and is skipped elsewhere. A path the revision does not hold is skipped.

An item that fails to fetch does not stop the prefetch. The first items that fail are each printed, and past a limit the rest are counted. An item that fails for a cause already printed, as a path below a link that failed to load, is counted and not printed. The command then exits with the error code of its highest-severity failure.

**Usage:** `lore repository prefetch [OPTIONS] [file]`

###### **Arguments:**

* `<file>` — Path to a prefetch file, as `lore clone --prefetch` takes one: one repository-relative path per line, a directory ending with `/`, `/` for the root

###### **Options:**

* `--all` — Fetch the content of every file of the revision instead of the paths a prefetch file names
* `--url <url>` — URL of the repository to fetch, as `lore clone` takes it. Fetches into the shared store for that URL instead of the store of the instance the command runs in
* `--revision <revision>` — Revision to fetch. Defaults to the latest revision on the remote of the instance's current branch, or of the repository's default branch with `--url`
* `--branch <branch>` — Branch whose latest revision on the remote to fetch
* `--shared-store-path <path>` — Directory holding the shared store to fetch into, instead of the default one for the remote



## `lore repository delete`

Delete a repository

**Usage:** `lore repository delete <url>`

###### **Arguments:**

* `<url>` — URL of repository, or a bare name or ID resolved against this repository's remote



## `lore repository rename`

Rename a repository

The repository keeps its ID, so instances, links and layers that refer to it keep working without a new clone. The old name is free once the rename completes: a clone or lookup by the old name finds no repository, and another repository can take it unless the remote's registry keeps it. Renaming takes the permission that deleting the repository takes: `owner` or `admin`, or `write` for the repository's creator.

A rename the remote may have stopped after its checks passed fails as incomplete, with exit code 54, naming the repository by a URL that carries its ID. Running the same rename again on that URL is safe and completes it; if another repository has taken the new name meanwhile, rename the repository back to its old name. A rename that fails as disconnected can also be incomplete. A rename to the name the repository already holds succeeds.

**Usage:** `lore repository rename --name <new-name> [url]`

###### **Arguments:**

* `<url>` — URL of repository, or a bare name or ID resolved against the current instance's remote. Defaults to the repository of the current instance

###### **Options:**

* `--name <new-name>` — The new name of the repository



## `lore repository verify`

Verify repository state consistency

**Usage:** `lore repository verify [OPTIONS] [COMMAND]`

###### **Subcommands:**

* `state` — Verify repository state consistency (default)
* `fragment` — Verify a specific fragment in the local store

###### **Options:**

* `--path <path>` — Optional path in the repository to start verification from (for state verification)
* `--heal` — Attempt to heal discrepancies found in a new staged state



## `lore repository verify state`

Verify repository state consistency (default)

**Usage:** `lore repository verify state [OPTIONS]`

###### **Options:**

* `--path <path>` — Optional path in the repository to start verification from
* `--heal` — Attempt to heal discrepancies found in a new staged state



## `lore repository verify fragment`

Verify a specific fragment in the local store

**Usage:** `lore repository verify fragment [OPTIONS] <HASH>`

###### **Arguments:**

* `<HASH>` — Fragment hash to verify

###### **Options:**

* `--context <CONTEXT>` — Context part of the address to verify
* `--heal` — Attempt to heal if verification fails (remote only)



## `lore repository dump`

Dump repository state information

**Usage:** `lore repository dump [OPTIONS]`

###### **Options:**

* `--path <path>` — Optional path in the repository to start dumping from
* `--revision <revision>` — Optional revision to dump
* `--max-depth <max-depth>` — Optional max depth of tree dump



## `lore repository gc`

Run a full garbage collection pass on the local repository store

**Usage:** `lore repository gc`



## `lore repository store`

Access the repository data store

**Usage:** `lore repository store <COMMAND>`

###### **Subcommands:**

* `immutable` — Operations on the immutable store



## `lore repository store immutable`

Operations on the immutable store

**Usage:** `lore repository store immutable <COMMAND>`

###### **Subcommands:**

* `query` — Query the store



## `lore repository store immutable query`

Query the store

**Usage:** `lore repository store immutable query [OPTIONS] <ADDRESS>`

###### **Arguments:**

* `<ADDRESS>` — Fragment address to query

###### **Options:**

* `--recurse` — Recurse into subfragments



## `lore repository metadata`

Repository metadata operations

**Usage:** `lore repository metadata <COMMAND>`

###### **Subcommands:**

* `get` — Get metadata from the repository (omit key to list all)
* `set` — Set metadata on the repository
* `clear` — Clear metadata from the repository



## `lore repository metadata get`

Get metadata from the repository (omit key to list all)

**Usage:** `lore repository metadata get [key]`

###### **Arguments:**

* `<key>` — Attribute to get (omit to list all)



## `lore repository metadata set`

Set metadata on the repository

**Usage:** `lore repository metadata set [OPTIONS] [pairs]...`

###### **Arguments:**

* `<pairs>` — Metadata key/value pairs

###### **Options:**

* `--binary` — Indicator that values are paths to binary files
* `--numeric` — Indicator that values are numeric (u64)



## `lore repository metadata clear`

Clear metadata from the repository

**Usage:** `lore repository metadata clear [keys]...`

###### **Arguments:**

* `<keys>` — Keys to clear (omit to clear all user-defined keys)



## `lore repository instance`

Instance management

**Usage:** `lore repository instance <COMMAND>`

###### **Subcommands:**

* `list` — List the registered instances of this repository that the local store can read. A virtual instance is listed with its VFS, `swfs` or `fuse`. If the Lore service runs the command, the listing also says whether the instance is mounted. Otherwise the mount state is unknown. An instance whose VFS can't be read is listed with `(vfs unreadable)`, and a warning gives the reason
* `prune` — Remove stale instance registrations: paths that no longer exist, paths that hold no revision, paths that now hold a different instance, and registrations whose data is missing from the local store or malformed. An SWFS instance is kept while its `.lore` remains in the external root, even when it's not mounted, and so is an instance whose external directory can't be checked, as while the external root is unavailable. Paths are judged as this machine sees them, so this can discard work: an instance in use on another machine or in another container is removed too, and loses its current branch, current revision and staged state. Its files stay, but it no longer opens and has to be cloned again. Run with --dry-run first to list what would be removed and remove nothing
* `delete` — Delete the current instance: unmount (if a virtual instance), deregister from mutable store, and delete associated directories
* `move` — Move the current instance to a new path
* `clone` — Clone the current instance to a new path as an instance of its own, on the same revision, branch and staged state. The new instance shares the instance's data blocks, and cloning is refused where the destination's filesystem or volume cannot share them unless --allow-copy is given. A FUSE instance on Linux is cloned into a FUSE instance the service mounts at the path, copying only its Lore directory and local changes, which the volume of the external root holds. The instance must use a shared store, and the path must not be inside another instance. While cloning runs, commands on the instance, and commands from other processes on every instance over the store, wait for it where they open the store. An instance delete waits too, since it opens the store to deregister the instance before it removes any file. An instance move renames an on-disk instance before it opens the store, so a move makes cloning fail, or on Windows is refused while cloning lists one of its directories



## `lore repository instance list`

List the registered instances of this repository that the local store can read. A virtual instance is listed with its VFS, `swfs` or `fuse`. If the Lore service runs the command, the listing also says whether the instance is mounted. Otherwise the mount state is unknown. An instance whose VFS can't be read is listed with `(vfs unreadable)`, and a warning gives the reason

**Usage:** `lore repository instance list`



## `lore repository instance prune`

Remove stale instance registrations: paths that no longer exist, paths that hold no revision, paths that now hold a different instance, and registrations whose data is missing from the local store or malformed. An SWFS instance is kept while its `.lore` remains in the external root, even when it's not mounted, and so is an instance whose external directory can't be checked, as while the external root is unavailable. Paths are judged as this machine sees them, so this can discard work: an instance in use on another machine or in another container is removed too, and loses its current branch, current revision and staged state. Its files stay, but it no longer opens and has to be cloned again. Run with --dry-run first to list what would be removed and remove nothing

**Usage:** `lore repository instance prune`



## `lore repository instance delete`

Delete the current instance: unmount (if a virtual instance), deregister from mutable store, and delete associated directories

**Usage:** `lore repository instance delete`



## `lore repository instance move`

Move the current instance to a new path

**Usage:** `lore repository instance move <target-path>`

###### **Arguments:**

* `<target-path>` — Target path to move the instance to



## `lore repository instance clone`

Clone the current instance to a new path as an instance of its own, on the same revision, branch and staged state. The new instance shares the instance's data blocks, and cloning is refused where the destination's filesystem or volume cannot share them unless --allow-copy is given. A FUSE instance on Linux is cloned into a FUSE instance the service mounts at the path, copying only its Lore directory and local changes, which the volume of the external root holds. The instance must use a shared store, and the path must not be inside another instance. While cloning runs, commands on the instance, and commands from other processes on every instance over the store, wait for it where they open the store. An instance delete waits too, since it opens the store to deregister the instance before it removes any file. An instance move renames an on-disk instance before it opens the store, so a move makes cloning fail, or on Windows is refused while cloning lists one of its directories

**Usage:** `lore repository instance clone [OPTIONS] <target-path>`

###### **Arguments:**

* `<target-path>` — Path to create the new instance at; it must not exist, and must be on the instance's volume for the new instance to share its data blocks

###### **Options:**

* `--allow-copy` — Copy the instance's files where the new instance cannot share their data blocks, rather than refusing. A copy takes as long as writing every file, and commands wait for it as they wait while any instance is cloned



## `lore repository config`

Read a configuration value

**Usage:** `lore repository config <COMMAND>`

###### **Subcommands:**

* `get` — Get a configuration value



## `lore repository config get`

Get a configuration value

**Usage:** `lore repository config get <KEY>`

###### **Arguments:**

* `<KEY>` — The configuration key to read



## `lore repository update-path`

Update the stored path for this instance

**Usage:** `lore repository update-path`



## `lore branch`

Branch commands

**Usage:** `lore branch <COMMAND>`

###### **Subcommands:**

* `list` — List the local branches, or the remote's branches with `--remote`
* `info` — Get info about the given branch
* `create` — Create a new branch
* `switch` — Switch to a different branch
* `push` — Push commits to remote
* `merge` — Merge two branches
* `diff` — Diff two branches using the common ancestor base revision Will calculate the set of changes between source branch latest revision and the base revision that is not in the set of changes between the target branch latest revision and the base revision
* `archive` — Archive an existing branch
* `reset` — Reset local latest pointer for a branch
* `protect` — Protect a branch from direct pushes
* `unprotect` — Remove push protection from a branch
* `latest` — Branch latest related commands
* `metadata` — Branch metadata operations



## `lore branch list`

List the local branches, or the remote's branches with `--remote`

**Usage:** `lore branch list [OPTIONS]`

###### **Options:**

* `--archived` — Include archived local branches



## `lore branch info`

Get info about the given branch

**Usage:** `lore branch info [branch]`

###### **Arguments:**

* `<branch>` — Name of the branch



## `lore branch create`

Create a new branch

The command also creates the branch in each linked repository, except those linked with --disable-branching and those that refuse you. Where it can't start there, as the links pin revisions that diverged, the remote lacks the one it would start at or, as far as the local store knows, one below it, or the branch couldn't hold an uncommitted change below a link, the command fails and creates no branch. The branch is created in the layers last: where that fails, the repository already has the branch, and with --force the old one is replaced.

With --force, a branch the command finds under the name is archived, locally and, where it can be, on the remote, and the new branch takes the name. The repository's links are checked before anything is archived, but not those of its layers. Where the archive fails and the name is still taken, the command creates no branch and fails with the reason, such as that the branch is protected, that it is the default or the current branch, or that the remote refused. Where the remote's archive fails and the name is free, as where the remote can't be reached, the command creates the branch, and the remote may keep the old one.

Uncommitted edits come along to the new branch, and locks stay with the branch that holds them. Where the server serves causal locks, the command names each file with an edit marked dirty or staged whose lock the branch you leave holds for you, with the command that moves it, or, where the branch you come to is in another scope, the command that locks the file there. It doesn't ask the server with --local, --offline or --dry-run

**Usage:** `lore branch create [OPTIONS] <branch>`

###### **Arguments:**

* `<branch>` — Name of the branch

###### **Options:**

* `--id <id>` — Optional explicit branch ID (hex-encoded 16-byte identifier)
* `--scope <id|name>` — Scope to create the branch in, by ID or by the name of a live scope, which the remote is asked for. Without it a new branch inherits the scope of its parent, and an archived branch that `--id` restores keeps its scope. Push a branch created with `--scope` before the branches created off it: a branch the remote creates takes the scope of the nearest branch of its stack the remote holds, and keeps it. A server that predates scopes fails the create as unsupported, and puts a branch whose first push it receives in the default scope



## `lore branch switch`

Switch to a different branch

Uncommitted edits come along, unless --reset discards them, and locks stay with the branch that holds them. Where the server serves causal locks, the command names each file with an edit marked dirty, or staged under --force, whose lock the branch you leave holds for you, with the command that moves it, or, where the branch you come to is in another scope, the command that locks the file there. It doesn't ask the server with --local, --offline or --dry-run

**Usage:** `lore branch switch [OPTIONS] <branch> [revision]`

###### **Arguments:**

* `<branch>` — Name of the branch
* `<revision>` — Revision to switch to

###### **Options:**

* `--dry-run` — Do a dry run sync and only report what changes would be done, do not change anything in the file system
* `--local` — Keep last local latest revision, do not sync latest revision from remote (implied by offline mode)
* `--reset` — Reset any local modified files to match the incoming revision
* `--bare` — Only update anchor tracking without modifying or verifying files, useful for bare repositories. Don't commit after merging, reverting or cherry-picking in such an instance: the commit can delete a directory the instance never had on disk, with everything in it



## `lore branch push`

Push commits to remote

**Usage:** `lore branch push [OPTIONS] [branch]`

###### **Arguments:**

* `<branch>` — Optional name or identifier of the branch, push current branch if not specified

###### **Options:**

* `--fast-forward-merge` — Allow the server to fast-forward merge if the target branch head has moved



## `lore branch merge`

Merge two branches

**Usage:** `lore branch merge [OPTIONS] <branch|--id <branch-id>>
       merge [OPTIONS] <COMMAND>`

###### **Subcommands:**

* `unresolve` — Marks the merge unresolved
* `into` — Merge into branch
* `start` — Start a merge process
* `restart` — Restart the merge, resetting the current merge state
* `resolve` — Resolves the merge
* `abort` — Abort a merge process
* `conflicts` — Conflicts held by the merge in progress

###### **Arguments:**

* `<branch>` — Name of the source branch to merge into the current branch

###### **Options:**

* `--id <branch-id>` — ID of the source branch to merge into the current branch
* `--message <MESSAGE>` — Change the message for committing when no conflicts arise from the merge
* `--inherit-metadata <KEY>` — Carry this metadata key from the source revision onto the merge revision. Repeatable. Pass `*` to carry every key that is not reserved to the merge itself. Carries nothing when not given
* `--metadata <KEY=VALUE>` — Set this metadata on the merge revision, over what the merge carries and `merged-by`, as a string. The commit of the merge writes its own keys, such as `message` and `committed-by`, over it. Repeatable. The value starts after the first `=`. The key `branch` is refused
* `--link-message <PATH>` — Per-link auto commit message. Takes two values: <path> <message>. Can be specified multiple times



## `lore branch merge unresolve`

Marks the merge unresolved

**Usage:** `lore branch merge unresolve <paths|--targets <file>>`

###### **Arguments:**

* `<paths>` — Any number of paths or files to unresolve

###### **Options:**

* `--targets <file>` — Path to a targets file. Relative entries are resolved from the directory containing the targets file



## `lore branch merge into`

Merge into branch

A target branch whose latest revision the current branch has not merged is refused with exit status 41: merge the target branch into the current branch first.

**Usage:** `lore branch merge into [OPTIONS] <branch|--id <branch-id>> <MESSAGE>`

###### **Arguments:**

* `<branch>` — Name of the target branch to merge the current branch into
* `<MESSAGE>` — Commit message

###### **Options:**

* `--id <branch-id>` — ID of the target branch to merge the current branch into
* `--link <LINK>` — Merge only a specific linked repository at the given mount path
* `--ignore-links` — Merge only the main repository, skipping all linked repositories
* `--inherit-metadata <KEY>` — Carry this metadata key from the current branch onto the revision created on the target branch. Repeatable. Pass `*` to carry every key that is not reserved to the merge itself. Carries nothing when not given
* `--metadata <KEY=VALUE>` — Set this metadata on the revision created on the target branch, over what the merge carries and writes, as a string. Repeatable. The value starts after the first `=`. The key `branch` is refused



## `lore branch merge start`

Start a merge process

**Usage:** `lore branch merge start [OPTIONS] <branch|--id <branch-id>>`

###### **Arguments:**

* `<branch>` — Name of the source branch to merge into the current branch

###### **Options:**

* `--id <branch-id>` — ID of the source branch to merge into the current branch
* `--message <MESSAGE>` — Change the message for committing when no conflicts arise from the merge
* `--no-commit` — Disable auto commits even if no conflicts arise from the merge
* `--dry-run` — Do a dry run merge start and only report what changes would be done, do not change anything in the file system
* `--link <LINK>` — Merge only a specific linked repository at the given mount path
* `--ignore-links` — Merge only the main repository, skipping all linked repositories
* `--inherit-metadata <KEY>` — Carry this metadata key from the source revision onto the merge revision. Repeatable. Pass `*` to carry every key that is not reserved to the merge itself. Carries nothing when not given
* `--metadata <KEY=VALUE>` — Set this metadata on the merge revision, over what the merge carries and `merged-by`, as a string. The commit of the merge writes its own keys, such as `message` and `committed-by`, over it. With `--link`, after the merge stops on a conflict or runs with `--no-commit`, the `lore commit` of the whole instance that finishes it records this metadata only when given it as `--metadata`. Repeatable. The value starts after the first `=`. The key `branch` is refused
* `--link-message <PATH>` — Per-link auto commit message. Takes two values: <path> <message>. Can be specified multiple times



## `lore branch merge restart`

Restart the merge, resetting the current merge state

**Usage:** `lore branch merge restart <paths|--targets <file>>`

###### **Arguments:**

* `<paths>` — Any number of paths or files to restart

###### **Options:**

* `--targets <file>` — Path to a targets file. Relative entries are resolved from the directory containing the targets file



## `lore branch merge resolve`

Resolves the merge

**Usage:** `lore branch merge resolve [OPTIONS] [paths]...
       resolve <COMMAND>`

###### **Subcommands:**

* `mine` — Resolve using my changes
* `theirs` — Resolve using their changes

###### **Arguments:**

* `<paths>` — Any number of paths or files to reset

###### **Options:**

* `--targets <file>` — Path to a targets file. Relative entries are resolved from the directory containing the targets file



## `lore branch merge resolve mine`

Resolve using my changes

**Usage:** `lore branch merge resolve mine <paths|--targets <file>>`

###### **Arguments:**

* `<paths>` — Any number of paths or files to stage

###### **Options:**

* `--targets <file>` — Path to a targets file. Relative entries are resolved from the directory containing the targets file



## `lore branch merge resolve theirs`

Resolve using their changes

**Usage:** `lore branch merge resolve theirs <paths|--targets <file>>`

###### **Arguments:**

* `<paths>` — Any number of paths or files to stage

###### **Options:**

* `--targets <file>` — Path to a targets file. Relative entries are resolved from the directory containing the targets file



## `lore branch merge abort`

Abort a merge process

**Usage:** `lore branch merge abort [OPTIONS]`

###### **Options:**

* `--link <LINK>` — Abort only a specific linked repository merge at the given mount path
* `--ignore-links` — Abort only the main repository merge, keeping link pin updates



## `lore branch merge conflicts`

Conflicts held by the merge in progress

**Usage:** `lore branch merge conflicts <COMMAND>`

###### **Subcommands:**

* `list` — List every conflict the merge still holds



## `lore branch merge conflicts list`

List every conflict the merge still holds

**Usage:** `lore branch merge conflicts list`



## `lore branch diff`

Diff two branches using the common ancestor base revision Will calculate the set of changes between source branch latest revision and the base revision that is not in the set of changes between the target branch latest revision and the base revision

**Usage:** `lore branch diff [OPTIONS] <target>`

###### **Arguments:**

* `<target>` — Name of the target branch

###### **Options:**

* `--source <source>` — Name of the source branch
* `--auto-resolve` — Attempt to auto resolve conflicts if true
* `--file-diff` — If given, also print the patch of each listed file that has one, as `lore file diff` prints it: two-way for a revision diff, three-way for a branch diff. `-U`, `--ignore-space-at-eol` and `--ignore-space-change` need it
* `-U`, `--context <n>` — Number of unchanged context lines to show around each hunk

  Default value: `3`
* `--ignore-space-at-eol` — Treat lines that differ only in trailing whitespace as unchanged
* `--ignore-space-change` — Collapse runs of internal whitespace to a single space before comparing



## `lore branch archive`

Archive an existing branch

**Usage:** `lore branch archive [OPTIONS] <branch>`

###### **Arguments:**

* `<branch>` — Name of the branch to archive

###### **Options:**

* `--include-layers` — Also archive the branch in every configured layer
* `--layer <path>` — Also archive the branch in the layer at the given mount path
* `--include-links` — Also archive the branch in every configured link
* `--link <path>` — Also archive the branch in the link at the given mount path



## `lore branch reset`

Reset local latest pointer for a branch

**Usage:** `lore branch reset [OPTIONS] <revision>`

###### **Arguments:**

* `<revision>` — Revision to reset the local latest pointer to

###### **Options:**

* `--branch <branch>` — Branch to reset, or the current branch if not set



## `lore branch protect`

Protect a branch from direct pushes

**Usage:** `lore branch protect <branch>`

###### **Arguments:**

* `<branch>` — Name of the branch to protect



## `lore branch unprotect`

Remove push protection from a branch

**Usage:** `lore branch unprotect <branch>`

###### **Arguments:**

* `<branch>` — Name of the branch to unprotect



## `lore branch latest`

Branch latest related commands

**Usage:** `lore branch latest <COMMAND>`

###### **Subcommands:**

* `list` — List previous latest pointers of a branch



## `lore branch latest list`

List previous latest pointers of a branch

**Usage:** `lore branch latest list [OPTIONS] [LIMIT]`

###### **Arguments:**

* `<LIMIT>` — Max number of history entries to show

###### **Options:**

* `--branch <branch>` — Branch to query



## `lore branch metadata`

Branch metadata operations

**Usage:** `lore branch metadata <COMMAND>`

###### **Subcommands:**

* `get` — Get metadata from the branch (omit key to list all)
* `set` — Set metadata on the branch
* `clear` — Clear metadata from the branch



## `lore branch metadata get`

Get metadata from the branch (omit key to list all)

**Usage:** `lore branch metadata get [OPTIONS] [key]`

###### **Arguments:**

* `<key>` — Attribute to get (omit to list all)

###### **Options:**

* `--branch <branch>` — Branch name (uses current branch if not specified)



## `lore branch metadata set`

Set metadata on the branch

**Usage:** `lore branch metadata set [OPTIONS] [pairs]...`

###### **Arguments:**

* `<pairs>` — Metadata key/value pairs

###### **Options:**

* `--binary` — Indicator that values are paths to binary files
* `--numeric` — Indicator that values are numeric (u64)
* `--branch <branch>` — Branch name (uses current branch if not specified)



## `lore branch metadata clear`

Clear metadata from the branch

**Usage:** `lore branch metadata clear [OPTIONS] [keys]...`

###### **Arguments:**

* `<keys>` — Keys to clear (omit to clear all user-defined keys)

###### **Options:**

* `--branch <branch>` — Branch name (uses current branch if not specified)



## `lore revision`

Revision commands

**Usage:** `lore revision <COMMAND>`

###### **Subcommands:**

* `history` — List revisions of a repository
* `info` — Get info about a revision
* `commit` — Commit the staged state
* `amend` — Amend the latest commit's message
* `sync` — Synchronize to a given state of a repository
* `bisect` — Binary search for a change introduced between start (exclusive) and end (inclusive.)
* `diff` — Diff two revisions
* `find` — Find revision
* `restore` — Restore current revision as latest revision
* `cherry-pick` — Cherry-pick a revision onto the currently synced revision
* `revert` — Revert a revision from the currently synced revision
* `metadata` — Manage metadata of a given revision



## `lore revision history`

List revisions of a repository

**Usage:** `lore revision history [OPTIONS] [LENGTH]`

###### **Arguments:**

* `<LENGTH>` — Number of revisions to show

###### **Options:**

* `--revision <revision>` — Start listing from the specified revision. If not specified, start listing from the current branch latest revision
* `--branch <branch>` — Show branch revisions
* `--only-branch` — Stop when reaching a revision on a different branch (includes the branch point revision)
* `--oneline` — Output each revision on one line only



## `lore revision info`

Get info about a revision

**Usage:** `lore revision info [OPTIONS] [revision]`

###### **Arguments:**

* `<revision>` — Revision to get info for

###### **Options:**

* `--delta` — Show delta information
* `--metadata` — Show file metadata information
* `--repository-id <id>` — Read the revision in the repository with this ID, through this instance. In another repository, a revision that names no branch, or no revision, is taken on its default branch



## `lore revision commit`

Commit the staged state

**Usage:** `lore revision commit [OPTIONS] <MESSAGE>`

###### **Arguments:**

* `<MESSAGE>` — Commit message

###### **Options:**

* `--link <LINK>` — Commit only changes in this linked repository (mount path relative to repo root)
* `--link-message <PATH>` — Per-link commit message. Takes two values: <path> <message>. Can be specified multiple times
* `--layer <LAYER>` — Commit only changes in this layer (mount path relative to repo root)
* `--layer-message <PATH>` — Per-layer commit message. Takes two values: <path> <message>. Can be specified multiple times
* `--metadata <KEY=VALUE>` — Set this metadata on each revision the commit creates, over what the commit writes, as a string. In a commit of the whole instance, a `--link-message` or `--layer-message` replaces `message` on its revision. Repeatable. The value starts after the first `=`. The key `branch` is refused



## `lore revision amend`

Amend the latest commit's message

**Usage:** `lore revision amend <MESSAGE>`

###### **Arguments:**

* `<MESSAGE>` — Commit message



## `lore revision sync`

Synchronize to a given state of a repository

**Usage:** `lore revision sync [OPTIONS] [revision]`

**Command Alias:** `synchronize`

###### **Arguments:**

* `<revision>` — Revision to synchronize to: a whole hash signature, `[branch]@<number>`, `[branch]@LATEST`, or `<branch>@<hash>`. The `@` is optional, a target given without it applying to the branch you are on. A revision identifies the branch it was created on, and syncing moves onto that branch. A branch point can also identify the child branch by naming that child branch

###### **Options:**

* `--forward-changes` — Keep local changes: where the revision changes, deletes or moves a file that is modified, added or deleted locally, leave the local file as it is and apply the rest of the revision. Without it such a sync is refused. Cannot be combined with `--force`, which overwrites local changes
* `--reset` — Reset any local modified files to match the incoming revision
* `--root-file <path>` — Root files for dependency-based selective sync (only sync changes for these files and their dependencies, and the whole folder that replaces a link they lie in). A root file inside a link is skipped. Don't commit after merging, reverting or cherry-picking in such an instance: the commit can delete a directory the instance never had on disk, with everything in it
* `--dependency-tag <tag>` — Tags to filter dependencies by during dependency-based sync
* `--dependency-recursive` — Follow transitive dependencies recursively during dependency-based sync
* `--dependency-depth-limit <depth>` — Maximum dependency traversal depth (0 means unlimited)

  Default value: `0`
* `--view <file>` — View filter file to leave the working files materialized under, changing which subset of the repository is on disk. Without it the instance keeps the view it holds



## `lore revision bisect`

Binary search for a change introduced between start (exclusive) and end (inclusive.)

**Usage:** `lore revision bisect --start <start_revision> --end <end_revision>`

###### **Options:**

* `--start <start_revision>` — The latest revision known to not have the change
* `--end <end_revision>` — The earliest revision known to have the change



## `lore revision diff`

Diff two revisions

**Usage:** `lore revision diff [OPTIONS] <revision_source>`

###### **Arguments:**

* `<revision_source>` — Source revision to compare

###### **Options:**

* `--target <revision_target>` — Target revision to compare, by default the current revision
* `--path <PATH>` — Optional path in repository
* `--targets <file>` — Path to a targets file. Relative entries are resolved from the directory containing the targets file
* `--file-diff` — If given, also print the patch of each listed file that has one, as `lore file diff` prints it: two-way for a revision diff, three-way for a branch diff. `-U`, `--ignore-space-at-eol` and `--ignore-space-change` need it
* `-U`, `--context <n>` — Number of unchanged context lines to show around each hunk

  Default value: `3`
* `--ignore-space-at-eol` — Treat lines that differ only in trailing whitespace as unchanged
* `--ignore-space-change` — Collapse runs of internal whitespace to a single space before comparing



## `lore revision find`

Find revision

**Usage:** `lore revision find <COMMAND>`

###### **Subcommands:**

* `metadata` — Find revision by metadata
* `number` — Find revision by number



## `lore revision find metadata`

Find revision by metadata

**Usage:** `lore revision find metadata <key> [value]`

###### **Arguments:**

* `<key>` — Metadata key to search for
* `<value>` — Metadata value to match with



## `lore revision find number`

Find revision by number

**Usage:** `lore revision find number <NUMBER>`

###### **Arguments:**

* `<NUMBER>` — Revision number to search for



## `lore revision restore`

Restore current revision as latest revision

**Usage:** `lore revision restore [MESSAGE]`

###### **Arguments:**

* `<MESSAGE>` — Commit message



## `lore revision cherry-pick`

Cherry-pick a revision onto the currently synced revision

**Usage:** `lore revision cherry-pick [OPTIONS] <revision>
       cherry-pick [OPTIONS] [revision] <COMMAND>`

###### **Subcommands:**

* `unresolve` — Marks the cherry-pick unresolved
* `restart` — Restart the cherry-pick, resetting the current cherry-pick state
* `resolve` — Resolve conflicts
* `abort` — Abort a cherry-pick

###### **Arguments:**

* `<revision>` — Target revision to cherry-pick

###### **Options:**

* `--message <MESSAGE>` — Change the message for committing when no conflicts arise from the cherry-pick
* `--no-commit` — Disable auto commits even if no conflicts arise from the cherry-pick
* `--inherit-metadata <KEY>` — Carry this metadata key from the picked revision onto the revision this creates. Repeatable. Pass `*` to carry every key that is not reserved to the cherry-pick itself. Carries nothing when not given



## `lore revision cherry-pick unresolve`

Marks the cherry-pick unresolved

**Usage:** `lore revision cherry-pick unresolve <paths|--targets <file>>`

###### **Arguments:**

* `<paths>` — Any number of paths or files to target

###### **Options:**

* `--targets <file>` — Path to a targets file. Relative entries are resolved from the directory containing the targets file



## `lore revision cherry-pick restart`

Restart the cherry-pick, resetting the current cherry-pick state

**Usage:** `lore revision cherry-pick restart <paths|--targets <file>>`

###### **Arguments:**

* `<paths>` — Any number of paths or files to target

###### **Options:**

* `--targets <file>` — Path to a targets file. Relative entries are resolved from the directory containing the targets file



## `lore revision cherry-pick resolve`

Resolve conflicts

**Usage:** `lore revision cherry-pick resolve <paths|--targets <file>>
       resolve <COMMAND>`

###### **Subcommands:**

* `mine` — Resolve using my changes
* `theirs` — Resolve using the incoming changes

###### **Arguments:**

* `<paths>` — Any number of paths or files to target

###### **Options:**

* `--targets <file>` — Path to a targets file. Relative entries are resolved from the directory containing the targets file



## `lore revision cherry-pick resolve mine`

Resolve using my changes

**Usage:** `lore revision cherry-pick resolve mine <paths|--targets <file>>`

###### **Arguments:**

* `<paths>` — Any number of paths or files to target

###### **Options:**

* `--targets <file>` — Path to a targets file. Relative entries are resolved from the directory containing the targets file



## `lore revision cherry-pick resolve theirs`

Resolve using the incoming changes

**Usage:** `lore revision cherry-pick resolve theirs <paths|--targets <file>>`

###### **Arguments:**

* `<paths>` — Any number of paths or files to target

###### **Options:**

* `--targets <file>` — Path to a targets file. Relative entries are resolved from the directory containing the targets file



## `lore revision cherry-pick abort`

Abort a cherry-pick

**Usage:** `lore revision cherry-pick abort`



## `lore revision revert`

Revert a revision from the currently synced revision

**Usage:** `lore revision revert [OPTIONS] <revision>
       revert [OPTIONS] [revision] <COMMAND>`

###### **Subcommands:**

* `unresolve` — Marks the revert unresolved
* `restart` — Restart the revert, resetting the current revert state
* `resolve` — Resolve conflicts
* `abort` — Abort a revert

###### **Arguments:**

* `<revision>` — Target revision to revert

###### **Options:**

* `--message <MESSAGE>` — Change the message for committing when no conflicts arise from the revert
* `--no-commit` — Disable auto commits even if no conflicts arise from the revert



## `lore revision revert unresolve`

Marks the revert unresolved

**Usage:** `lore revision revert unresolve <paths|--targets <file>>`

###### **Arguments:**

* `<paths>` — Any number of paths or files to target

###### **Options:**

* `--targets <file>` — Path to a targets file. Relative entries are resolved from the directory containing the targets file



## `lore revision revert restart`

Restart the revert, resetting the current revert state

**Usage:** `lore revision revert restart <paths|--targets <file>>`

###### **Arguments:**

* `<paths>` — Any number of paths or files to target

###### **Options:**

* `--targets <file>` — Path to a targets file. Relative entries are resolved from the directory containing the targets file



## `lore revision revert resolve`

Resolve conflicts

**Usage:** `lore revision revert resolve <paths|--targets <file>>
       resolve <COMMAND>`

###### **Subcommands:**

* `mine` — Resolve using my changes
* `theirs` — Resolve using the incoming changes

###### **Arguments:**

* `<paths>` — Any number of paths or files to target

###### **Options:**

* `--targets <file>` — Path to a targets file. Relative entries are resolved from the directory containing the targets file



## `lore revision revert resolve mine`

Resolve using my changes

**Usage:** `lore revision revert resolve mine <paths|--targets <file>>`

###### **Arguments:**

* `<paths>` — Any number of paths or files to target

###### **Options:**

* `--targets <file>` — Path to a targets file. Relative entries are resolved from the directory containing the targets file



## `lore revision revert resolve theirs`

Resolve using the incoming changes

**Usage:** `lore revision revert resolve theirs <paths|--targets <file>>`

###### **Arguments:**

* `<paths>` — Any number of paths or files to target

###### **Options:**

* `--targets <file>` — Path to a targets file. Relative entries are resolved from the directory containing the targets file



## `lore revision revert abort`

Abort a revert

**Usage:** `lore revision revert abort`



## `lore revision metadata`

Manage metadata of a given revision

**Usage:** `lore revision metadata <COMMAND>`

###### **Subcommands:**

* `clear` — Clear metadata for a staged revision
* `get` — Get metadata from a revision
* `set` — Set metadata on for a staged revision



## `lore revision metadata clear`

Clear metadata for a staged revision

**Usage:** `lore revision metadata clear`



## `lore revision metadata get`

Get metadata from a revision

**Usage:** `lore revision metadata get [OPTIONS] [key]`

###### **Arguments:**

* `<key>` — Attribute to get metadata for

###### **Options:**

* `--revision <revision>` — Revision to get metadata for



## `lore revision metadata set`

Set metadata on for a staged revision

**Usage:** `lore revision metadata set [OPTIONS] [pairs]...`

###### **Arguments:**

* `<pairs>` — Metadata key/value pairs

###### **Options:**

* `--binary` — Indicator that values are paths to files



## `lore file`

File commands

**Usage:** `lore file <COMMAND>`

###### **Subcommands:**

* `info` — Get info about the given file or directory
* `metadata` — Manage metadata of a given file or directory
* `dependency` — Manage file dependencies of files outside links
* `unmergeable` — Decide whether files are unmergeable, or show what decides it
* `stage` — Stage changes for commit
* `dirty` — Mark files as dirty so they show up in `lore status` and get picked up by directory-scoped `lore stage` (no content is read or staged)
* `unstage` — Unstage changes to a file or directory
* `reset` — Reset changes to a path or file to the current revision, discarding your local changes
* `obliterate` — Obliterate a file or fragment
* `history` — List revisions of a file
* `audit` — Attribute each line of a file to the revision that last changed it
* `diff` — Show differences between two revisions of a file
* `write` — Write data to a specific location
* `hash` — Hash a local file



## `lore file info`

Get info about the given file or directory

**Usage:** `lore file info [OPTIONS] <paths|--targets <file>>`

###### **Arguments:**

* `<paths>` — Any number of paths or files

###### **Options:**

* `--targets <file>` — Path to a targets file containing all the paths to all files. Relative entries are resolved from the directory containing the targets file
* `--revision <revision>` — Revision to get info from
* `--local` — If given, calculate the local file system size and hash based on the current local filter
* `--filtered` — If given, calculate the repository size based on the current local filter



## `lore file metadata`

Manage metadata of a given file or directory

**Usage:** `lore file metadata <COMMAND>`

###### **Subcommands:**

* `clear` — Clear metadata for a staged file
* `get` — Get metadata from a file
* `set` — Set metadata on for a staged file



## `lore file metadata clear`

Clear metadata for a staged file

**Usage:** `lore file metadata clear <PATH>`

###### **Arguments:**

* `<PATH>` — File path to clear metadata for



## `lore file metadata get`

Get metadata from a file

**Usage:** `lore file metadata get [OPTIONS] <PATH> [key]`

###### **Arguments:**

* `<PATH>` — File to get metadata for
* `<key>` — Attribute to get metadata for

###### **Options:**

* `--revision <revision>` — Revision to get metadata for



## `lore file metadata set`

Set metadata on for a staged file

**Usage:** `lore file metadata set [OPTIONS] <PATH> [pairs]...`

###### **Arguments:**

* `<PATH>` — File path to set metadata on
* `<pairs>` — Metadata key/value pairs

###### **Options:**

* `--binary` — Indicator that values are paths to files



## `lore file dependency`

Manage file dependencies of files outside links

**Usage:** `lore file dependency <COMMAND>`

###### **Subcommands:**

* `add` — Add dependency edges from a source file to one or more dependency files
* `remove` — Remove dependency edges from a source file to one or more dependency files
* `list` — List dependencies or dependents for files



## `lore file dependency add`

Add dependency edges from a source file to one or more dependency files

**Usage:** `lore file dependency add [OPTIONS] <SOURCE> [dependencies]...`

###### **Arguments:**

* `<SOURCE>` — Source file that depends on the listed dependencies
* `<dependencies>` — One or more dependency file paths

###### **Options:**

* `--tag <tag>` — Tags to apply to all added dependency edges
* `--force` — Skip cycle detection



## `lore file dependency remove`

Remove dependency edges from a source file to one or more dependency files

**Usage:** `lore file dependency remove [OPTIONS] <SOURCE> [dependencies]...`

###### **Arguments:**

* `<SOURCE>` — Source file to remove dependencies from
* `<dependencies>` — One or more dependency file paths to remove

###### **Options:**

* `--tag <tag>` — Remove only specific tags instead of entire edges



## `lore file dependency list`

List dependencies or dependents for files

**Usage:** `lore file dependency list [OPTIONS] [paths]...`

###### **Arguments:**

* `<paths>` — Paths to list dependencies for (all files if omitted)

###### **Options:**

* `--reverse` — List dependents instead of dependencies
* `--recursive` — Recursively resolve transitive dependencies
* `--tag <tag>` — Filter by tag
* `--depth <limit>` — Maximum recursion depth (0 = unlimited)

  Default value: `0`
* `--revision <revision>` — Revision to query (defaults to staged/current)



## `lore file unmergeable`

Decide whether files are unmergeable, or show what decides it

**Usage:** `lore file unmergeable <COMMAND>`

###### **Subcommands:**

* `set` — Make files unmergeable, whatever the repository's extension list says
* `clear` — Make files mergeable, whatever the repository's extension list says
* `auto` — Remove files' own decisions, so the repository's extension list decides
* `show` — Show whether files are unmergeable, and what decided it: the file's own decision, the repository's extension list, or neither



## `lore file unmergeable set`

Make files unmergeable, whatever the repository's extension list says.

Stages each file with the decision, as any staged file is staged: the next commit records the decision with what the working tree holds then, a deletion included, so edits to the file that aren't staged yet go into that commit too. That commit reads every file staged, one whose content is unchanged included. Nothing on disk changes. A directory stands for every file below it, except the files below a link's mount, and a path naming a link, its mount or a path inside it is refused. A file that is unmergeable by its own decision already is left as it is.

Files the view leaves out are reached only with `--force`, as a forced stage reaches them: without it, a directory passes them by and a path naming one is refused. A file the view leaves out, with no file in the working tree at its path, keeps its committed content where only decisions are staged for it, and `lore --force unstage` takes its decision back.

**Usage:** `lore file unmergeable set <paths|--targets <file>>`

###### **Arguments:**

* `<paths>` — Any number of paths or files

###### **Options:**

* `--targets <file>` — Path to a targets file containing all the paths to all files. Relative entries are resolved from the directory containing the targets file



## `lore file unmergeable clear`

Make files mergeable, whatever the repository's extension list says.

Stages each file with the decision, as `set` does: the next commit records it with what the working tree holds then, a deletion included.

**Usage:** `lore file unmergeable clear <paths|--targets <file>>`

###### **Arguments:**

* `<paths>` — Any number of paths or files

###### **Options:**

* `--targets <file>` — Path to a targets file containing all the paths to all files. Relative entries are resolved from the directory containing the targets file



## `lore file unmergeable auto`

Remove files' own decisions, so the repository's extension list decides.

Stages each file without a decision of its own, as `set` stages one: the next commit records it with what the working tree holds then, a deletion included.

**Usage:** `lore file unmergeable auto <paths|--targets <file>>`

###### **Arguments:**

* `<paths>` — Any number of paths or files

###### **Options:**

* `--targets <file>` — Path to a targets file containing all the paths to all files. Relative entries are resolved from the directory containing the targets file



## `lore file unmergeable show`

Show whether files are unmergeable, and what decided it: the file's own decision, the repository's extension list, or neither.

Reads the staged revision, so a decision staged and not committed yet shows. Every file the paths name is shown, those the view leaves out included. The extension list is read from the remote, or from the local store with `--local` or `--offline` and where the remote can't be reached. Changes nothing.

**Usage:** `lore file unmergeable show <paths|--targets <file>>`

###### **Arguments:**

* `<paths>` — Any number of paths or files

###### **Options:**

* `--targets <file>` — Path to a targets file containing all the paths to all files. Relative entries are resolved from the directory containing the targets file



## `lore file stage`

Stage changes for commit.

Without `--scan` or `--force`, directory paths (including `.`) stage only files already marked dirty under that directory; clean or unmarked files are skipped. Mark files first with `lore file dirty` (or `lore status --scan` to reconcile dirty flags in bulk), or pass `--scan` here to walk the filesystem and stage in one pass.

Specific file paths are checked against the filesystem and staged if content differs from the current revision, regardless of their dirty flag.

`--scan` walks the filesystem under the given paths, marks every detected modification/add/delete dirty, and stages them in one step.

`--force` walks a directory path as `--scan` does and stages everything in it but Lore's own entries, past the ignore file and the view: unchanged files included, with the deletion of what the working tree no longer holds, except what the view leaves out.

**Usage:** `lore file stage [OPTIONS] <paths|--targets <file>>
       stage [OPTIONS] <COMMAND>`

###### **Subcommands:**

* `move` — Move or rename a file or directory
* `merge` — Stage as a merge

###### **Arguments:**

* `<paths>` — Any number of paths or files

###### **Options:**

* `--case <case>` — Case change handling

  Possible values:
  - `error`:
    Generate error on case mismatch
  - `keep`:
    Keep current case in repository (update file system)
  - `rename`:
    Rename case in repository (keep file system)

* `--scan` — Walk the filesystem under the given paths to detect modified, added, and deleted files.

   Detected changes are marked dirty and staged in a single pass. Use this when changes were made externally (without going through `lore dirty`), or to recover after losing track of dirty state. Equivalent in effect to running `lore status --scan` followed by `lore stage`, but performed in one traversal.

   Without `--scan` or `--force`, directory staging stages only files already marked dirty under that directory — mark them first with `lore dirty <paths>`, or run `lore status --scan` to reconcile dirty flags across a tree. Single-file stage paths are always checked against the filesystem regardless of this flag.
* `--targets <file>` — Path to a targets file containing all the paths to all files. Relative entries are resolved from the directory containing the targets file



## `lore file stage move`

Move or rename a file or directory

**Usage:** `lore file stage move <from> <to>`

###### **Arguments:**

* `<from>` — Original path of file
* `<to>` — New path of file



## `lore file stage merge`

Stage as a merge

**Usage:** `lore file stage merge <paths|--targets <file>>`

###### **Arguments:**

* `<paths>` — Any number of paths or files

###### **Options:**

* `--targets <file>` — Path to a targets file containing all the paths to all files. Relative entries are resolved from the directory containing the targets file



## `lore file dirty`

Mark files as dirty so they show up in `lore status` and get picked up by directory-scoped `lore stage` (no content is read or staged).

Use when files were changed externally and you want to notify Lore of specific paths without performing a full filesystem walk. For bulk reconciliation across a tree, prefer `lore status --scan` or `lore stage --scan`.

**Usage:** `lore file dirty [OPTIONS] [paths]... [COMMAND]`

###### **Subcommands:**

* `move` — Mark a file as moved (dirty)
* `copy` — Mark a file as copied (dirty)

###### **Arguments:**

* `<paths>` — Any number of paths or files

###### **Options:**

* `--targets <file>` — Path to a targets file containing all the paths to all files. Relative entries are resolved from the directory containing the targets file
* `--check-dirty` — Mark a file the current revision holds only where its name, size, mode or modified time changed.

   Its name as the file system spells it is compared with the name Lore holds for it, a rename marked with `lore dirty move` included, its size and its mode with the current revision, and its modified time with its modified-time record. A file that matches is left unmarked, and its dirty mark is cleared unless it is staged or marked moved, or lies in a folder of a linked repository that another link also mounts. No content is read, so a file with no record is marked, as is each file of a FUSE instance.



## `lore file dirty move`

Mark a file as moved (dirty)

**Usage:** `lore file dirty move <from> <to>`

###### **Arguments:**

* `<from>` — Original path of file
* `<to>` — New path of file



## `lore file dirty copy`

Mark a file as copied (dirty)

**Usage:** `lore file dirty copy <from> <to>`

###### **Arguments:**

* `<from>` — Source path of file
* `<to>` — Destination path of copy



## `lore file unstage`

Unstage changes to a file or directory

**Usage:** `lore file unstage <paths|--targets <file>>`

###### **Arguments:**

* `<paths>` — Any number of paths or files to unstage

###### **Options:**

* `--targets <file>` — Path to a targets file. Relative entries are resolved from the directory containing the targets file



## `lore file reset`

Reset changes to a path or file to the current revision, discarding your local changes

**Usage:** `lore file reset [OPTIONS] <paths|--targets <file>>`

###### **Arguments:**

* `<paths>` — Any number of paths or files

###### **Options:**

* `--purge` — Delete every file the revision does not hold within the view: untracked files, whatever the ignore file says, and files the view excludes. Nested repositories stay. With `--force` the view is not applied, and the files it excludes are restored
* `--targets <file>` — Path to a targets file containing all the paths to all files. Relative entries are resolved from the directory containing the targets file
* `--revision <revision>` — Revision to reset files to
* `--last-merged-from <branch>` — If given, the files will be reset to the last point of merge from this branch, or the branch point from this branch if no merge has been performed. The branch is one the current branch was created from, or one created from the current branch
* `--mine` — Reset to the version this branch held going into that merge rather than the version the conflict was resolved with
* `--theirs` — Reset to the version the merged branch brought in rather than the version the conflict was resolved with



## `lore file obliterate`

Obliterate a file or fragment

**Usage:** `lore file obliterate <--address <ADDRESS>|--path <PATH>>`

###### **Options:**

* `--address <ADDRESS>` — Address of a blob
* `--path <PATH>` — Path to a file



## `lore file history`

List revisions of a file

**Usage:** `lore file history [OPTIONS] <PATH> [LENGTH]`

###### **Arguments:**

* `<PATH>` — File path to get revisions for
* `<LENGTH>` — Number of revisions to show

###### **Options:**

* `--revision <revision>` — Revision to start from
* `--branch <branch>` — Show branch revisions
* `--depth <depth>` — Number of revisions to search initially
* `--oneline` — Output each revision on one line only



## `lore file audit`

Attribute each line of a file to the revision that last changed it

**Usage:** `lore file audit [OPTIONS] <PATH>`

###### **Arguments:**

* `<PATH>` — File path to attribute

###### **Options:**

* `--revision <revision>` — Revision to read the file at: a revision signature, `[branch]@<number>`, `[branch]@LATEST` or `<branch>@<hash>`, optionally followed by `~<count>` to step back that many parents. Without it the file is read at the revision the instance is synced to, and the file on disk is accounted for
* `--max-revisions <n>` — Comparisons of the file's predecessor chain to make, 0 for no limit.

   This bounds the work, not the number of revisions the answer can name. A comparison against the revision that added the file resolves that revision too, and a comparison at a revision that left the file alone resolves none, so the rows reported can be one more or one fewer than the bound allows.

  Default value: `100`
* `--ignore-space-at-eol` — Treat lines that differ only in trailing whitespace as unchanged

   On by default, unlike `lore file diff`: attribution asks who wrote a line, and trailing-space or line-ending churn does not answer that. Turn it off with --no-ignore-space-at-eol.
* `--no-ignore-space-at-eol` — Count a line that differs only in trailing whitespace as changed
* `--ignore-space-change` — Collapse runs of internal whitespace to a single space before comparing

   Leaves a reindented line with the revision that wrote its text.



## `lore file diff`

Show differences between two revisions of a file

**Usage:** `lore file diff [OPTIONS] [paths]...`

###### **Arguments:**

* `<paths>` — Any number of paths or files

###### **Options:**

* `--source <revision_source>` — Optional signature of the source revision to diff from, by default the current revision
* `--target <revision_target>` — Optional signature of the target revision to diff to, by default the current file system state
* `--diff3` — If given, produce three-way merge output with conflict markers instead of a two-way unified diff
* `-U`, `--context <n>` — Number of unchanged context lines to show around each hunk

  Default value: `3`
* `--ignore-space-at-eol` — Treat lines that differ only in trailing whitespace as unchanged
* `--ignore-space-change` — Collapse runs of internal whitespace to a single space before comparing
* `--targets <file>` — Path to a targets file containing all the paths to all files. Relative entries are resolved from the directory containing the targets file



## `lore file write`

Write data to a specific location

**Usage:** `lore file write [OPTIONS] --output <OUTPUT>`

###### **Options:**

* `--address <ADDRESS>` — Address of a blob
* `--path <PATH>` — Path to a file
* `--revision <REVISION>` — Revision specifier
* `--output <OUTPUT>` — Path to a destination



## `lore file hash`

Hash a local file

**Usage:** `lore file hash [OPTIONS] [paths]...`

###### **Arguments:**

* `<paths>` — Any number of paths or files to unstage

###### **Options:**

* `--targets <file>` — Path to a targets file. Relative entries are resolved from the directory containing the targets file



## `lore auth`

Authentication commands

**Usage:** `lore auth <COMMAND>`

###### **Subcommands:**

* `login` — Authenticate the CLI
* `info` — Display identity information for the current user or specified user IDs
* `list` — List all stored authentication identities
* `logout` — Remove stored authentication and authorization tokens
* `clear` — Clear all stored authentication data



## `lore auth login`

Authenticate the CLI

**Usage:** `lore auth login [OPTIONS] [remote-url]`

###### **Arguments:**

* `<remote-url>` — Server URL

###### **Options:**

* `--token-type <TOKEN_TYPE>` — Token type for non-interactive login (e.g. "api-key", "eg1", "lore")
* `--token <TOKEN>` — Token value for non-interactive login (requires --token-type). Read from `LORE_TOKEN` when omitted. Unsafe: a value given here is visible to other users in the process table and is kept in the shell history
* `--client-id <CLIENT_ID>` — Log in as this confidential client registered with the identity provider, authenticating with its client secret
* `--client-secret <CLIENT_SECRET>` — Client secret for --client-id. Read from `LORE_CLIENT_SECRET` when omitted. Unsafe: a value given here is visible to other users in the process table and is kept in the shell history
* `--auth-url <AUTH_URL>` — Auth service URL with scheme (e.g. `ucs-auth://auth.example.com`). Required when logging in with `--token` outside a repository without a remote-url
* `--no-browser` — Avoid opening a browser to login
* `--reuse-session` — Keep the stored login instead of logging in again while its session is valid



## `lore auth info`

Display identity information for the current user or specified user IDs

**Usage:** `lore auth info [OPTIONS] [user-id]...`

###### **Arguments:**

* `<user-id>` — User IDs to resolve (omit for current user)

###### **Options:**

* `--with-identity-token` — Include cached identity tokens in the output
* `--with-access-token` — Include the current repository's access token in the output
* `--with-claims` — Include the claims of the current repository's access token in the output



## `lore auth list`

List all stored authentication identities

**Usage:** `lore auth list [OPTIONS]`

###### **Options:**

* `--with-token` — Include cached tokens in the output



## `lore auth logout`

Remove stored authentication and authorization tokens

**Usage:** `lore auth logout [OPTIONS]`

###### **Options:**

* `--auth-url <auth-url>` — Auth service URL (omit to use current repository's auth URL)
* `--resource <resource>` — Resource ID to remove a specific authorization (e.g. "urc-{id}")
* `--user-id <user-id>` — User ID to remove (omit to remove all identities)



## `lore auth clear`

Clear all stored authentication data

**Usage:** `lore auth clear`



## `lore layer`

Layer commands

**Usage:** `lore layer <COMMAND>`

###### **Subcommands:**

* `add` — Add a repository layer
* `remove` — Remove a repository layer
* `list` — List repository layers



## `lore layer add`

Add a repository layer

**Usage:** `lore layer add [OPTIONS] <path> <repository> <path>`

###### **Arguments:**

* `<path>` — Path in the current repository where the layer should be placed
* `<repository>` — Repository to add as a layer, either an ID or a name
* `<path>` — Path in the layer repository where the layer should start

###### **Options:**

* `--metadata <metadata>` — Metadata key to use for matching revisions



## `lore layer remove`

Remove a repository layer

**Usage:** `lore layer remove [OPTIONS] <path> [repository]`

###### **Arguments:**

* `<path>` — Path in the current repository where the layer is placed
* `<repository>` — Repository placed as a layer. Optional when the target path matches a single configured layer; required to disambiguate when multiple layers share the same target path

###### **Options:**

* `--purge` — Also delete untracked files and all directories inside the layer mount



## `lore layer list`

List repository layers

**Usage:** `lore layer list`



## `lore logfile`

Logfile commands

**Usage:** `lore logfile <COMMAND>`

###### **Subcommands:**

* `info` — Info



## `lore logfile info`

Info

**Usage:** `lore logfile info`



## `lore login`

Authenticate the CLI

**Usage:** `lore login [OPTIONS] [remote-url]`

###### **Arguments:**

* `<remote-url>` — Server URL

###### **Options:**

* `--token-type <TOKEN_TYPE>` — Token type for non-interactive login (e.g. "api-key", "eg1", "lore")
* `--token <TOKEN>` — Token value for non-interactive login (requires --token-type). Read from `LORE_TOKEN` when omitted. Unsafe: a value given here is visible to other users in the process table and is kept in the shell history
* `--client-id <CLIENT_ID>` — Log in as this confidential client registered with the identity provider, authenticating with its client secret
* `--client-secret <CLIENT_SECRET>` — Client secret for --client-id. Read from `LORE_CLIENT_SECRET` when omitted. Unsafe: a value given here is visible to other users in the process table and is kept in the shell history
* `--auth-url <AUTH_URL>` — Auth service URL with scheme (e.g. `ucs-auth://auth.example.com`). Required when logging in with `--token` outside a repository without a remote-url
* `--no-browser` — Avoid opening a browser to login
* `--reuse-session` — Keep the stored login instead of logging in again while its session is valid



## `lore link`

Link commands

**Usage:** `lore link <COMMAND>`

###### **Subcommands:**

* `add` — Link to the given point in the repository and subpath from the given repository
* `remove` — Remove the link at the given point in the repository
* `update` — Update every mount of the linked repository to a new pin
* `list` — List all links in the repository
* `info` — Show detailed information about the link at the given path



## `lore link add`

Link to the given point in the repository and subpath from the given repository

**Usage:** `lore link add [OPTIONS] <link_path> <repository> <source_path>`

###### **Arguments:**

* `<link_path>` — Path in the current repository where the repository should be linked in
* `<repository>` — Name, ID or URL of a repository on this repository's remote
* `<source_path>` — Path in the link repository that should be linked in

###### **Options:**

* `--pin <pin>` — A branch or revision of the linked repository to pin the link to, defaulting to latest on the main branch, or to the revision the other mounts of the repository pin
* `--disable-branching` — Disable automatic branch creation in the linked repository



## `lore link remove`

Remove the link at the given point in the repository

**Usage:** `lore link remove <link_path>`

###### **Arguments:**

* `<link_path>` — Path in the current repository where the module is linked in



## `lore link update`

Update every mount of the linked repository to a new pin

**Usage:** `lore link update [OPTIONS] <link_path>`

###### **Arguments:**

* `<link_path>` — Path in the repository where the link should be updated

###### **Options:**

* `--pin <pin>` — A branch or revision of the linked repository to pin the link to, defaulting to latest on the current branch



## `lore link list`

List all links in the repository

**Usage:** `lore link list [OPTIONS]`

###### **Options:**

* `--staged` — Only show links with staged changes



## `lore link info`

Show detailed information about the link at the given path

**Usage:** `lore link info <link_path>`

###### **Arguments:**

* `<link_path>` — Path in the repository of the link to describe



## `lore status`

Show current repository status.

Reports the staged revision (if any) plus the files and directories currently marked dirty. By default no filesystem walk is performed — only the tracked dirty flags are read, so changes made without prior `lore dirty` or `--scan` will not appear.

Pass `--scan` to walk the filesystem under the given paths, reconcile every file against the current revision, and refresh dirty flags (setting them on detected modifications/adds/deletes and clearing stale ones). The refreshed flags are persisted so subsequent `lore stage` / `lore status` calls see an accurate picture without rescanning.

**Usage:** `lore status [OPTIONS] [PATH]...`

###### **Arguments:**

* `<PATH>` — Optional paths in repository

###### **Options:**

* `--scan` — Walk the filesystem under the given paths and reconcile every file against the current revision.

   Detected modifications, adds, and deletes are marked dirty; stale dirty flags are cleared. The refreshed flags are persisted in the staged state so subsequent `lore stage` and `lore status` calls see an accurate picture without rescanning.

   Without `--scan`, status reports only what is currently tracked: the staged revision (if any) plus files already marked dirty. Mark files individually with `lore dirty` for targeted updates, or pass `--scan` here for bulk reconciliation.
* `--check-dirty` — Verify already-dirty files against the filesystem without a full scan.

   Each file currently marked dirty is re-checked: one whose on-disk content still matches the tracked revision (same size, and same content when the modification time differs) has its dirty flag cleared and is dropped from the report, unless it is also staged. Adds, moves, copies, and deletes are always reported. The refreshed flags are persisted, so this requires write access.
* `--reset` — Drop the existing staged anchor before computing status. Combine with --scan to scan from a clean slate
* `--revision-only` — Only show revision info, skip all diffs
* `--count` — Count directories and files (staged state if present, else current revision; view-filtered)
* `--targets <file>` — Path to a targets file. Relative entries are resolved from the directory containing the targets file



## `lore clone`

Clone a remote repository into the given path

Cloning needs the remote, so `--offline` does not keep it from connecting: it prepares the new instance for working offline instead. With it, as with `--cache`, cloning into an instance that writes its files caches every file metadata block of the cloned revision, which staging and committing write to, so both work without the remote, and fails if it cannot. A bare or virtual instance writes no files and reads them from the remote when a command needs them.

**Usage:** `lore clone [OPTIONS] <url> [path]`

###### **Arguments:**

* `<url>` — URL of repository
* `<path>` — Path to clone into

###### **Options:**

* `--view <view>` — Optional client side view filter file
* `--revision <revision>` — Optional revision to sync
* `--branch <branch>` — Optional branch to sync (shorthand for a full revision specifier)
* `--bare` — Clone without files, only fetch latest revision tree. Don't commit after merging, reverting or cherry-picking in such an instance: the commit can delete a directory the instance never had on disk, with everything in it
* `--direct-file-write` — On Windows, write files past the file cache. A clone writes every file directly, with no temporary file, with or without this option. Applies to this clone only: the new instance's `[file] direct_write` setting is left as it is, and later commands follow that setting
* `--vfs <VFS>` — Virtual File System type. When not 'none', creates a VFS as the repository directory, over a shared store as if --use-shared-store were given

  Default value: `none`

  Possible values:
  - `none`:
    No virtual file system; files are materialized directly on disk
  - `default`:
    Use whichever VFS system is preferred based on the user's system
  - `swfs`:
    Use Epic's Split Write File System as the Virtual File System. An SWFS instance keeps its content in the shared store of its remote. Creating the instance makes that store if it doesn't exist
  - `fuse`:
    A writable virtual instance: a Linux FUSE mount served by the Lore service

* `--layer <repository>` — Layer to add
* `--layer-metadata <key>` — Metadata key to link layer revisions with
* `--prefetch <file>` — Access recording whose paths a virtual instance warms in the background (one path per line, directories ending with `/`)
* `--use-shared-store` — Use the shared store rather than create a local immutable store. A VFS always does
* `--shared-store-path <SHARED_STORE_PATH>` — Use this path rather than the system default as the shared store location
* `--no-tracking` — Clone without local repository tracking (memory-only stores)
* `--root-file <path>` — Root files for dependency-based selective cloning (only clone these files and their dependencies). A root file inside a link is skipped. Don't commit after merging, reverting or cherry-picking in such an instance: the commit can delete a directory the instance never had on disk, with everything in it
* `--dependency-tag <tag>` — Tags to filter dependencies by during dependency-based cloning
* `--dependency-recursive` — Follow transitive dependencies recursively during dependency-based cloning
* `--dependency-depth-limit <depth>` — Maximum dependency traversal depth (0 means unlimited)

  Default value: `0`
* `--max-capacity <fragments>` — Fragments the new instance's store holds before eviction removes some, defaults to 2000000. The periodic eviction pass treats a value below 1048576 as 1048576. Ignored over a shared store and with --no-tracking
* `--max-size <bytes>` — Bytes the new instance's store holds before compaction reclaims space, defaults to 10 GiB. Ignored over a shared store and with --no-tracking



## `lore stage`

Stage changes for commit.

Without `--scan` or `--force`, a directory path (including `.`) stages only files already marked dirty under that directory. No filesystem walk is performed; clean or unmarked files are skipped. Mark files first with `lore dirty` (or `lore status --scan` to reconcile in bulk), or pass `--scan` here to discover and stage in one pass.

Specific file path: checked against the filesystem and staged if its on-disk content differs from the current revision, regardless of its dirty flag.

`--scan`: forces a filesystem walk under the given paths, marks modified, added, and deleted files dirty, and stages them in one step. Use this when changes were made externally without going through `lore dirty`, or to recover after losing track of dirty state.

`--force`: walks a directory path as `--scan` does and stages everything in it but Lore's own entries, past the ignore file and the view: unchanged files included, with the deletion of what the working tree no longer holds, except what the view leaves out. `lore --force stage .` stages the whole working tree.

**Usage:** `lore stage [OPTIONS] <paths|--targets <file>>
       stage [OPTIONS] <COMMAND>`

###### **Subcommands:**

* `move` — Move or rename a file or directory
* `merge` — Stage as a merge

###### **Arguments:**

* `<paths>` — Any number of paths or files

###### **Options:**

* `--case <case>` — Case change handling

  Possible values:
  - `error`:
    Generate error on case mismatch
  - `keep`:
    Keep current case in repository (update file system)
  - `rename`:
    Rename case in repository (keep file system)

* `--scan` — Walk the filesystem under the given paths to detect modified, added, and deleted files.

   Detected changes are marked dirty and staged in a single pass. Use this when changes were made externally (without going through `lore dirty`), or to recover after losing track of dirty state. Equivalent in effect to running `lore status --scan` followed by `lore stage`, but performed in one traversal.

   Without `--scan` or `--force`, directory staging stages only files already marked dirty under that directory — mark them first with `lore dirty <paths>`, or run `lore status --scan` to reconcile dirty flags across a tree. Single-file stage paths are always checked against the filesystem regardless of this flag.
* `--targets <file>` — Path to a targets file containing all the paths to all files. Relative entries are resolved from the directory containing the targets file



## `lore stage move`

Move or rename a file or directory

**Usage:** `lore stage move <from> <to>`

###### **Arguments:**

* `<from>` — Original path of file
* `<to>` — New path of file



## `lore stage merge`

Stage as a merge

**Usage:** `lore stage merge <paths|--targets <file>>`

###### **Arguments:**

* `<paths>` — Any number of paths or files

###### **Options:**

* `--targets <file>` — Path to a targets file containing all the paths to all files. Relative entries are resolved from the directory containing the targets file



## `lore dirty`

Mark files as dirty so they show up in `lore status` and get picked up by `lore stage` (no content is read or staged).

Use this when your editor or build tool has modified files and you want to inform Lore of the change without performing a full `--scan`. For bulk reconciliation across a tree, prefer `lore status --scan` or `lore stage --scan`.

**Usage:** `lore dirty [OPTIONS] [paths]... [COMMAND]`

###### **Subcommands:**

* `move` — Mark a file as moved (dirty)
* `copy` — Mark a file as copied (dirty)

###### **Arguments:**

* `<paths>` — Any number of paths or files

###### **Options:**

* `--targets <file>` — Path to a targets file containing all the paths to all files. Relative entries are resolved from the directory containing the targets file
* `--check-dirty` — Mark a file the current revision holds only where its name, size, mode or modified time changed.

   Its name as the file system spells it is compared with the name Lore holds for it, a rename marked with `lore dirty move` included, its size and its mode with the current revision, and its modified time with its modified-time record. A file that matches is left unmarked, and its dirty mark is cleared unless it is staged or marked moved, or lies in a folder of a linked repository that another link also mounts. No content is read, so a file with no record is marked, as is each file of a FUSE instance.



## `lore dirty move`

Mark a file as moved (dirty)

**Usage:** `lore dirty move <from> <to>`

###### **Arguments:**

* `<from>` — Original path of file
* `<to>` — New path of file



## `lore dirty copy`

Mark a file as copied (dirty)

**Usage:** `lore dirty copy <from> <to>`

###### **Arguments:**

* `<from>` — Source path of file
* `<to>` — Destination path of copy



## `lore unstage`

Unstage changes to a file or directory

**Usage:** `lore unstage <paths|--targets <file>>`

###### **Arguments:**

* `<paths>` — Any number of paths or files to unstage

###### **Options:**

* `--targets <file>` — Path to a targets file. Relative entries are resolved from the directory containing the targets file



## `lore reset`

Reset changes to a file or directory

**Usage:** `lore reset [OPTIONS] <paths|--targets <file>>`

###### **Arguments:**

* `<paths>` — Any number of paths or files

###### **Options:**

* `--purge` — Delete every file the revision does not hold within the view: untracked files, whatever the ignore file says, and files the view excludes. Nested repositories stay. With `--force` the view is not applied, and the files it excludes are restored
* `--targets <file>` — Path to a targets file containing all the paths to all files. Relative entries are resolved from the directory containing the targets file
* `--revision <revision>` — Revision to reset files to
* `--last-merged-from <branch>` — If given, the files will be reset to the last point of merge from this branch, or the branch point from this branch if no merge has been performed. The branch is one the current branch was created from, or one created from the current branch
* `--mine` — Reset to the version this branch held going into that merge rather than the version the conflict was resolved with
* `--theirs` — Reset to the version the merged branch brought in rather than the version the conflict was resolved with



## `lore diff`

Show differences between two revisions of a file

**Usage:** `lore diff [OPTIONS] [paths]...`

###### **Arguments:**

* `<paths>` — Any number of paths or files

###### **Options:**

* `--source <revision_source>` — Optional signature of the source revision to diff from, by default the current revision
* `--target <revision_target>` — Optional signature of the target revision to diff to, by default the current file system state
* `--diff3` — If given, produce three-way merge output with conflict markers instead of a two-way unified diff
* `-U`, `--context <n>` — Number of unchanged context lines to show around each hunk

  Default value: `3`
* `--ignore-space-at-eol` — Treat lines that differ only in trailing whitespace as unchanged
* `--ignore-space-change` — Collapse runs of internal whitespace to a single space before comparing
* `--targets <file>` — Path to a targets file containing all the paths to all files. Relative entries are resolved from the directory containing the targets file



## `lore history`

List revisions of a repository

**Usage:** `lore history [OPTIONS] [LENGTH]`

###### **Arguments:**

* `<LENGTH>` — Number of revisions to show

###### **Options:**

* `--revision <revision>` — Start listing from the specified revision. If not specified, start listing from the current branch latest revision
* `--branch <branch>` — Show branch revisions
* `--only-branch` — Stop when reaching a revision on a different branch (includes the branch point revision)
* `--oneline` — Output each revision on one line only



## `lore commit`

Commit the staged revision

**Usage:** `lore commit [OPTIONS] <MESSAGE>`

###### **Arguments:**

* `<MESSAGE>` — Commit message

###### **Options:**

* `--link <LINK>` — Commit only changes in this linked repository (mount path relative to repo root)
* `--link-message <PATH>` — Per-link commit message. Takes two values: <path> <message>. Can be specified multiple times
* `--layer <LAYER>` — Commit only changes in this layer (mount path relative to repo root)
* `--layer-message <PATH>` — Per-layer commit message. Takes two values: <path> <message>. Can be specified multiple times
* `--metadata <KEY=VALUE>` — Set this metadata on each revision the commit creates, over what the commit writes, as a string. In a commit of the whole instance, a `--link-message` or `--layer-message` replaces `message` on its revision. Repeatable. The value starts after the first `=`. The key `branch` is refused



## `lore sync`

Synchronize to a repository state

**Usage:** `lore sync [OPTIONS] [revision]`

**Command Alias:** `synchronize`

###### **Arguments:**

* `<revision>` — Revision to synchronize to: a whole hash signature, `[branch]@<number>`, `[branch]@LATEST`, or `<branch>@<hash>`. The `@` is optional, a target given without it applying to the branch you are on. A revision identifies the branch it was created on, and syncing moves onto that branch. A branch point can also identify the child branch by naming that child branch

###### **Options:**

* `--forward-changes` — Keep local changes: where the revision changes, deletes or moves a file that is modified, added or deleted locally, leave the local file as it is and apply the rest of the revision. Without it such a sync is refused. Cannot be combined with `--force`, which overwrites local changes
* `--reset` — Reset any local modified files to match the incoming revision
* `--root-file <path>` — Root files for dependency-based selective sync (only sync changes for these files and their dependencies, and the whole folder that replaces a link they lie in). A root file inside a link is skipped. Don't commit after merging, reverting or cherry-picking in such an instance: the commit can delete a directory the instance never had on disk, with everything in it
* `--dependency-tag <tag>` — Tags to filter dependencies by during dependency-based sync
* `--dependency-recursive` — Follow transitive dependencies recursively during dependency-based sync
* `--dependency-depth-limit <depth>` — Maximum dependency traversal depth (0 means unlimited)

  Default value: `0`
* `--view <file>` — View filter file to leave the working files materialized under, changing which subset of the repository is on disk. Without it the instance keeps the view it holds



## `lore push`

Push commits to remote

**Usage:** `lore push [OPTIONS] [branch]`

###### **Arguments:**

* `<branch>` — Optional name or identifier of the branch, push current branch if not specified

###### **Options:**

* `--fast-forward-merge` — Allow the server to fast-forward merge if the target branch head has moved



## `lore lock`

Lock file

**Usage:** `lore lock <COMMAND>`

###### **Subcommands:**

* `acquire` — Acquire lock on file(s)
* `status` — Get lock status on file(s)
* `query` — Query the lock status given a branch, owner or path
* `release` — Release lock on file(s)
* `renew` — Renew lock on file(s)



## `lore lock acquire`

Acquire lock on file(s)

Leaves out a path outside your view, or one that is ignored and not in your revision: it takes and moves no lock on the file, names it and why it's left out, and doesn't fail for it. With --force, it leaves out no path, so it locks a file outside your view, and fails for one your revision doesn't hold. With --from and no paths, it moves the branch's locks whether or not your view holds the files. Against a server that doesn't serve causal locks, or in a dry run that names paths, what you've staged decides in place of your revision

**Usage:** `lore lock acquire <paths|--branch <branch>|--partial|--override-indeterminate|--owner <user>|--from <branch>>`

###### **Arguments:**

* `<paths>` — Any number of file paths to lock

###### **Options:**

* `--branch <branch>` — Branch where lock is to be acquired
* `--partial` — Keep the locks the server grants even where it denies others, and go on through every group of files the server takes at once, rather than stop at the first denial. A server that doesn't serve causal locks ignores it
* `--override-indeterminate` — Lock a file whose history on the branch can't be placed ahead of or behind its chain latest. Needs a repository Owner or Admin; a server that doesn't serve causal locks ignores it
* `--owner <user>` — User, by name or ID, the locks are held for, rather than the caller. Needs a repository Owner or Admin
* `--from <branch>` — Move the locks this branch holds for you to the current branch, or the one --branch names, with no moment at which another branch can take them: those on the paths, or with no paths every one it holds in the current repository, not those in repositories it links. A path it holds no lock on is acquired; with no paths the command takes no new lock, and fails, naming the file, for a lock that ends before it moves. A lock that moves stays yours, whoever --owner names. Needs a branch in the same scope and a server that serves causal locks



## `lore lock status`

Get lock status on file(s)

Doesn't check a file outside your view, or one that is ignored and not in your revision: it names each such file and why it's left out, and someone can hold its lock. With --force, it leaves out no file. Against a server that doesn't serve causal locks, what you've staged decides in place of your revision

**Usage:** `lore lock status [OPTIONS] [paths]...`

###### **Arguments:**

* `<paths>` — Any number of file paths to get the lock status

###### **Options:**

* `--branch <branch>` — Branch where lock was acquired



## `lore lock query`

Query the lock status given a branch, owner or path

Against a server that serves causal locks, a query shows when each lock expires, and one without --path asks only the current repository and leaves out the locks in repositories it links.

With --path, it doesn't check a file outside your view, or one that is ignored and not in your revision: it names the file and why it's left out, and someone can hold its lock. With --force, it leaves out no file. Against a server that serves causal locks, it can't look up a file that your revision doesn't hold, also with --force: it lists no lock, though someone can hold one. Against a server that doesn't, what you've staged decides in place of your revision

**Usage:** `lore lock query [OPTIONS]`

###### **Options:**

* `--branch <branch-name>` — Branch to query locks on. By default every branch, or the current branch with `--path`; with a server that serves causal locks, every branch in the current branch's scope, or with `--path` every branch of the file's scope
* `--owner <owner-id>` — Owner to query locks belonging to them. Can't be combined with `--path`
* `--path <path>` — Path to query lock information on. Can't be combined with `--owner`



## `lore lock release`

Release lock on file(s)

You can name a file whether or not your view holds it. A path that is ignored and not in your revision is left out and named, unless you give --force. Against a server that doesn't serve causal locks, what you've staged decides in place of your revision.

With --force, release the locks on the paths, or with no paths every lock the branch holds, whoever holds them, unless --owner names a user. Against a server that serves causal locks, releasing the caller's own locks needs only that the caller holds them; releasing another user's needs a repository Owner or Admin. On a server without authentication, which records every caller as one user, every lock counts as the caller's own, but such a server refuses a release of paths for another named user it records a lock for. With paths, against a server that serves causal locks, it reads each file's lock first, and a lock of the caller's, or with --owner any lock, that changes hands before its release stays held, left out of "Lock released on files:" and of the count of locks released. With no paths, a listed lock that moves to another branch, or to a user other than the one --owner names, before its release stays held and is left out likewise. With no paths, or with --holder, it releases only the current repository's locks, not those in repositories it links

**Usage:** `lore lock release [OPTIONS] [paths]...`

###### **Arguments:**

* `<paths>` — Any number of file paths to release the lock

###### **Options:**

* `--branch <branch>` — Branch where lock was acquired
* `--owner <owner>` — Release only the locks this user, by name or ID, holds: on the paths, or with --force and no paths, those the branch holds. A file on which the user holds no lock counts as one without a lock

   Beside paths, your own ID, and the username your login's token carries, always name you. For any other, the command fails before it releases any lock where no single user has the name and no user the ID; where the server can't look users up, it's taken as an ID, unless it's the display name that token carries. Without paths, a name the server doesn't know is taken as an ID.

   Against a server that serves causal locks, the locks of another user need --force. On one without authentication, so do the locks it records for `<unknown>`, which can be yours, unless you run without an identity or with an identity token alone. Against a server that doesn't serve them, the command reads the locks on the paths first: one that passes to another user around that read can still be released, and one taken just before it can be missed
* `--holder <user>` — With --force and no paths, release every lock this user, by name or ID, holds in the repository, on whichever branch holds it, and the user's reservations. With --dry-run, lists the user's held locks only. Needs a repository Owner or Admin, and a server that serves causal locks



## `lore lock renew`

Renew lock on file(s)

A lock on a server that serves causal locks expires seven days after it was taken, moved to another branch or last renewed. Renews the locks the branch holds for you on the paths, or with no paths every lock it holds for you in the current repository, whether or not your view holds the files. A lock in a repository it links is renewed by its path. A path that is ignored and not in your revision is left out and named. Any other path your revision doesn't hold fails it before it renews any lock, and so does an ignored one with --force. Prints each file with the time its lock now expires, then names each file whose lock the branch doesn't hold for you, and fails where there is one. With no paths it can't name a lock that had already gone, such as one that expired: name the paths to find out. Needs a server that serves causal locks

**Usage:** `lore lock renew [OPTIONS] [paths]...`

###### **Arguments:**

* `<paths>` — Any number of file paths to renew the lock

###### **Options:**

* `--branch <branch>` — Branch that holds the lock



## `lore scope`

Manage the scopes of the repository

**Usage:** `lore scope <COMMAND>`

###### **Subcommands:**

* `create` — Create a scope, and print its ID. The name `default` is reserved. With the ID of an archived scope, restore that scope under the name
* `info` — Show a scope, named by its ID or by the name of a live scope, with its live latest count: how many latest entries, tombstones and pending marks the server's lock store holds for it, where the server has a causal lock store
* `rename` — Rename a live scope. The default scope can't be renamed
* `archive` — Archive a scope: its name stops naming it, and its branches keep working. The default scope can't be archived
* `purge` — Purge a scope permanently, by its ID: remove its record, its name and the latest entries, tombstones and pending marks the server's lock store lists for it. Locks held in the scope stay until they're released, concluded or expire. Refused while a live branch is in the scope, which leaves the scope archived. Once that check passes the purge marks the scope, and from then on it can't be restored. A purge that fails or stops part way leaves the scope archived, and purging it again finishes it. Don't create the scope again with its ID while another purge of it may still run. The server runs a purge to its end even when the command stops waiting for it. A scope already purged isn't found, and its ID can create a fresh scope with `lore scope create --id`; on a `DynamoDB` lock store, whose scope listing can lag its writes, an entry written shortly before the purge can outlive it. Needs `owner` or `admin` on the repository, or `write` on a server without authentication. The default scope can't be purged



## `lore scope create`

Create a scope, and print its ID. The name `default` is reserved. With the ID of an archived scope, restore that scope under the name

**Usage:** `lore scope create [OPTIONS] <name>`

###### **Arguments:**

* `<name>` — Name of the scope

###### **Options:**

* `--id <id>` — Optional explicit scope ID (hex-encoded 16-byte identifier). The ID of an archived scope restores that scope under the name



## `lore scope info`

Show a scope, named by its ID or by the name of a live scope, with its live latest count: how many latest entries, tombstones and pending marks the server's lock store holds for it, where the server has a causal lock store

**Usage:** `lore scope info <id|name>`

###### **Arguments:**

* `<id|name>` — ID of the scope, or name of a live scope



## `lore scope rename`

Rename a live scope. The default scope can't be renamed

**Usage:** `lore scope rename <id> <name>`

###### **Arguments:**

* `<id>` — ID of the scope
* `<name>` — New name of the scope



## `lore scope archive`

Archive a scope: its name stops naming it, and its branches keep working. The default scope can't be archived

**Usage:** `lore scope archive <id>`

###### **Arguments:**

* `<id>` — ID of the scope



## `lore scope purge`

Purge a scope permanently, by its ID: remove its record, its name and the latest entries, tombstones and pending marks the server's lock store lists for it. Locks held in the scope stay until they're released, concluded or expire. Refused while a live branch is in the scope, which leaves the scope archived. Once that check passes the purge marks the scope, and from then on it can't be restored. A purge that fails or stops part way leaves the scope archived, and purging it again finishes it. Don't create the scope again with its ID while another purge of it may still run. The server runs a purge to its end even when the command stops waiting for it. A scope already purged isn't found, and its ID can create a fresh scope with `lore scope create --id`; on a `DynamoDB` lock store, whose scope listing can lag its writes, an entry written shortly before the purge can outlive it. Needs `owner` or `admin` on the repository, or `write` on a server without authentication. The default scope can't be purged

**Usage:** `lore scope purge <id>`

###### **Arguments:**

* `<id>` — ID of the scope



## `lore service`

Manage the repository in a service process

**Usage:** `lore service <COMMAND>`

###### **Subcommands:**

* `run` — Run this process as the service
* `start` — Start the service, unless one is already running
* `stop` — Stop the running service
* `status` — Report whether the service is running, what it is doing, and where the external directories are
* `set-executable` — Set which executable is started as the service
* `set-use-automatically` — Set whether commands are carried out by the service
* `set-external-directory` — Move every virtual instance's external directory to a new external root



## `lore service run`

Run this process as the service

**Usage:** `lore service run`



## `lore service start`

Start the service, unless one is already running

**Usage:** `lore service start`



## `lore service stop`

Stop the running service

**Usage:** `lore service stop`



## `lore service status`

Report whether the service is running, what it is doing, and where the external directories are

**Usage:** `lore service status`



## `lore service set-executable`

Set which executable is started as the service

**Usage:** `lore service set-executable [path]`

###### **Arguments:**

* `<path>` — Path of the executable to start as the service. Leave empty to clear it



## `lore service set-use-automatically`

Set whether commands are carried out by the service

**Usage:** `lore service set-use-automatically <enabled>`

###### **Arguments:**

* `<enabled>` — Whether to carry commands out in the service

   `Set` rather than the default a `bool` field is given: this reads a value rather than being present or absent, and clap refuses a positional whose action takes none.

  Possible values: `true`, `false`




## `lore service set-external-directory`

Move every virtual instance's external directory to a new external root

Stops the running service and holds its socket until the move ends, then starts the service again. Renames the external root within its volume, and copies it to another volume, keeping holes, owners, permissions, attributes, access control lists and times, and refusing what a copy can't keep, such as a hard link. Refuses a service that runs inside another program, and a stop while a program is inside a virtual instance, unless --force, which detaches busy mounts lazily. Ctrl-C before the final switch undoes a move, and up to just before an --adopt or --abandon writes anything ends it; one it interrupts after that is finished, not undone. Ctrl-C while the command finishes an earlier interrupted move ends it, and leaves that move to recovery. With --dry-run, runs every check that needs nothing stopped and reports what the move would do; while a move is interrupted, it reports that move, and the target is checked once recovery has finished it.

**Usage:** `lore service set-external-directory [OPTIONS] <path>`

###### **Arguments:**

* `<path>` — The new external root: an absolute path, one relative to the working directory, or empty for the default location in the global data directory

###### **Options:**

* `--adopt` — Point the setting at the path, a root that holds this global data directory's marker, and move nothing
* `--abandon` — Give up the unavailable external root for a new, empty one at the path, and move nothing



## `lore notification`

Notifications

**Usage:** `lore notification <COMMAND>`

###### **Subcommands:**

* `subscribe` — Subscribe to events on the given repository



## `lore notification subscribe`

Subscribe to events on the given repository

**Usage:** `lore notification subscribe [seconds]`

###### **Arguments:**

* `<seconds>` — Time to be subscribed in seconds



## `lore completions`

Generate terminal autocompletions

**Usage:** `lore completions <shell> [path]`

###### **Arguments:**

* `<shell>` — Shell to generate autocompletions for

  Possible values: `bash`, `elvish`, `fish`, `powershell`, `zsh`

* `<path>` — Directory path to write the autocompletion script to



## `lore shared-store`

Manage the shared store

**Usage:** `lore shared-store <COMMAND>`

###### **Subcommands:**

* `create` — Create a shared store backed by a remote
* `info` — Show the shared store this repository uses
* `list` — Show information about the registry of shared stores
* `set-use-automatically` — Set whether new instances use a shared store without being asked to



## `lore shared-store create`

Create a shared store backed by a remote

**Usage:** `lore shared-store create [OPTIONS] <remote-url>`

###### **Arguments:**

* `<remote-url>` — Remote URL that will back the store

###### **Options:**

* `--path <path>` — Where to create the shared store
* `--make-default <MAKE_DEFAULT>` — Set this as the default shared store in the global config file, defaults to true

  Possible values: `true`, `false`

* `--max-size <bytes>` — Bytes the store holds before compaction reclaims space, defaults to 10 GiB. Change it later as `max_size` in the store's `shared_store.toml`
* `--max-capacity <fragments>` — Fragments the store holds before eviction removes some, defaults to 2000000. The periodic eviction pass treats a value below 1048576 as 1048576. Change it later as `max_capacity` in the store's `shared_store.toml`



## `lore shared-store info`

Show the shared store this repository uses

**Usage:** `lore shared-store info`



## `lore shared-store list`

Show information about the registry of shared stores

**Usage:** `lore shared-store list [OPTIONS]`

###### **Options:**

* `--include-instances <INCLUDE_INSTANCES>` — Look up the instances using each shared store. A virtual instance is listed with its VFS, `swfs` or `fuse`. If the Lore service runs the command, the listing also says whether the instance is mounted. A store another process still holds after a 3-second wait is listed without its instances, with a warning

  Possible values: `true`, `false`




## `lore shared-store set-use-automatically`

Set whether new instances use a shared store without being asked to

**Usage:** `lore shared-store set-use-automatically <enabled>`

###### **Arguments:**

* `<enabled>` — Whether to automatically use the shared store

  Possible values: `true`, `false`




<hr/>

<small><i>
    This document was generated automatically by
    <a href="https://crates.io/crates/clap-markdown"><code>clap-markdown</code></a>.
</i></small>
