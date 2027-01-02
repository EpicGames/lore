---
lep: 2026-12-23-difftool-command
title: Difftool command
authors:
  - Ben McCann
status: Draft
created: 2026-12-23
updated: 2026-12-23
---

# Difftool command

## Summary

This proposal adds `lore difftool` to review local changes in a viewer you configure. Like `lore diff`, it compares the current [revision](../glossary.md#revision) with the [working tree](../glossary.md#working-tree). For each edit the viewer shows a read-only copy of the stored version on the left and the actual working file on the right. You can save fixes directly to the working file.

## Motivation

When you review local changes before sending them for code review, you may want to fix a problem as soon as you spot it. [`lore diff`](../reference/lore-cli-commands.md#lore-diff) prints a patch for text and [reports `Binary files differ`](../../lore-revision/src/file/diff.rs) for a binary change. Neither gives your editor or asset viewer two complete files to compare. Exporting the old version by hand interrupts the review for every file.

## Goals / Non-Goals

### Goals

- Find working-tree changes the same way `lore diff` does.
- Review source code and binary assets in a configured viewer and save fixes directly to working files.
- Bound temporary space to one comparison at a time.

### Non-Goals

- Three-way comparison and conflict resolution.
- Git configuration import, automatic tool detection, and choosing a tool by file type.
- Changes to the behavior of `lore diff`, how Lore stages files, or how it stores content.

This proposal defers [staged comparisons](#review-only-staged-changes) and [directory comparison](#compare-whole-directories) to future LEPs.

## Proposed Design

### Selecting files

`lore difftool` takes the same [positional paths](../../lore-client/src/cli/commands/file.rs) as `lore diff`. With no paths, it reviews the whole working tree. A directory selects its descendants. Overlapping selections open each change once. Use `--` before a path that starts with a dash.

```bash
lore difftool
lore difftool src/
lore difftool main.rs utils.rs
```

At the start of the review, `lore difftool` takes the current revision from the instance's [anchor](../glossary.md#anchor). It uses that revision for every pair.

Both commands share [working-tree change discovery](../../lore-revision/src/file/diff.rs), including path filtering and move detection. They check the filesystem even for paths nobody marked [dirty](../glossary.md#dirty). They include both [staged](../glossary.md#stage) and unstaged edits, respect the [view filter](../glossary.md#view-filter), and apply [ignore rules](../developing/decisions/00027-ignore-filter-applies-to-untracked-paths-only.md) to untracked files.

Once Lore has the list of changes, `lore diff` generates patches. `lore difftool` uses the list to open file pairs without generating patches. If the scan [reports an unreadable path](../../lore-revision/src/state/os_diff.rs), `lore difftool` names it and stops before opening any pair. This prevents an unreadable directory from appearing as a list of deleted files.

### Configuring the viewer

Set `diff.tool` in your [user-level `cli.toml`](../reference/lore-cli-config.md#user-level-clitoml) and define the matching `difftool.<name>.cmd`. This example configures VS Code.

```toml
[diff]
tool = "vscode"

[difftool.vscode]
cmd = ["code", "--wait", "--diff"]
```

`cmd` is a nonempty array of strings. The first string names the executable by absolute path or by a bare name on the [caller's `PATH`](#security-considerations). Each remaining string supplies one literal argument. Lore reserves the tool names `prompt` and `trustExitCode` for [future settings](#prompts-file-sizes-and-exit-codes).

If there are no changes, Lore exits successfully without looking up the viewer. Otherwise, a missing selection, undefined tool, invalid command, or missing executable stops the review before export.

### Running the tool

Lore opens one pair at a time in repository path order without prompting. Moves and copies sort by destination. At the same path, a deletion comes before its replacement.

The CLI shows the action and paths on standard error and labels working files and read-only copies. For example, when you can edit `sky.png` in place, it prints `Opening sky.png (working file, editable)`.

The [global `--dry-run` option](../../lore-client/src/cli/cli.rs) lists the changes without looking up a tool, exporting files, or launching the viewer. The command rejects `--json` because the viewer controls its own output.

The CLI runs the program directly with its fixed arguments followed by two separate absolute paths, left first. For example, with the settings above, `lore difftool -- sky.png` runs a command like this.

```text
code --wait --diff /tmp/lore-93ab/left/sky.png /home/alex/project/sky.png
```

Lore waits for the program to exit before removing the temporary files and preparing the next pair. A graphical tool that detaches needs a wait option or a wrapper that waits. The tool inherits the standard streams. Lore prints no patch and starts no pager.

### Opening one pair

Lore exports the version from the current revision to a read-only temporary file on the left. The viewer opens the working file in place on the right.

The viewer saves directly to the working file, subject to its existing permissions. `lore difftool` doesn't change those permissions, stage or unstage paths, or mark files dirty. Saving in the viewer has the same effect as saving in any editor. A file you haven't staged stays unstaged.

For a missing side, Lore supplies an empty, read-only temporary file. It never creates a working file for a deletion.

| Change | Left file | Right file |
| --- | --- | --- |
| **Edit** | Stored version | Working file |
| **Addition** | Empty stand-in | New working file |
| **Deletion** | Stored version | Empty stand-in |
| **Move or copy with a known source** | Stored version at the original path | Working file at the destination |

Lore labels a missing side as absent, so the user can distinguish it from an existing empty file. The stand-in takes its name from the other side. Lore skips unchanged files, changes only to metadata, and directories themselves.

When `lore diff` identifies a move from `old.png` to `new.png`, the viewer compares the stored `old.png` with the working `new.png`. Selecting only the old path shows a deletion. Selecting only the new path shows an addition.

Lore keeps each pair's temporary files in a fresh private directory outside the working tree. It preserves the original filename and extension where the host can represent them safely. Otherwise it uses a generated name with a safe extension. No temporary file aliases a working file or a file in the store.

Lore checks working files through the instance's filesystem provider. In a [virtual instance](../glossary.md#virtual-instance), the viewer opens the path on the mounted working tree. Lore releases the filesystem operation and closes all temporary files before launch.

### Large and binary files

Lore uses the same [file export mechanism](../../lore-revision/src/file/write.rs) as `lore file write` to write each stored version directly to its temporary file. The [exporter](../../lore-storage/src/read.rs) streams large files in fragments. The viewer reads a working file in place.

Lore preserves the complete file contents. It skips text detection, decoding, and line-ending conversion. There's no text-size cutoff, truncation, or automatic skip for binary files. [Holes](../glossary.md#hole) read as zeros and can remain sparse where the filesystem supports it.

Change discovery can read working files to decide what differs. Lore exports only the stored version for the current pair, fetching missing [fragments](../glossary.md#fragment) [on demand](../explanation/system-design.md#125-lazy-fetch). It sets no size limit. An unavailable, unreadable, or [obliterated](../glossary.md#obliteration) file never counts as an absent side.

With [`--offline`](../../lore-client/src/cli/cli.rs), the comparison fails if discovery or export needs a fragment the local store lacks. The option doesn't govern the viewer's own reads. Opening a working file on a [virtual mount](../../lore-revision/src/fs/fuse/read.rs) can trigger a fetch through the mount.

### Failures and cleanup

If Lore can't validate a working file or finish a temporary file, including when it runs out of space, it stops before launching the viewer for that pair. Lore identifies the path, side, and cause. The viewer handles errors opening or saving the working file.

If Lore can't start or wait for the viewer, or a signal terminates the viewer, Lore stops the review. If the viewer exits normally with a nonzero status, Lore reports the status and continues.

On failure, disconnect, or [cancellation](../developing/decisions/00058-client-calls-stop-cooperatively-and-leave-what-a-crash-leaves.md), Lore starts no further exports and opens no more pairs. If you cancel during an export, Lore waits for pending work to finish. If a viewer is open, Lore waits for it to exit before cleaning up.

On every normal or handled exit, Lore removes only its temporary directory, including partial files. A cleanup failure stops further exports and reports the remaining directory without hiding the original error. Lore never copies edits from temporary files back to the working tree or undoes saves to working files.

### Future work

The initial implementation can ship with just the functionality that `diff` has and add the following as individual follow ups.

#### Revision selection and path lists

`--source` and `--target` would accept [Lore's revision identifiers](../glossary.md#revision-identifier). With `--target`, both sides would use read-only temporary files.

| Example | Left side | Right side |
| --- | --- | --- |
| `lore difftool --source main@7 -- sky.png` | `main@7` | Working file |
| `lore difftool --target main@9` | Current revision | `main@9` |
| `lore difftool --source main@7 --target main@9` | `main@7` | `main@9` |

As with [`lore diff`](../../lore-client/src/cli/commands/file.rs), `--targets <file>` would take a list of paths in place of positional paths. Each nonblank line would name one path, relative to the [directory holding the list](../../lore-client/src/cli/util.rs) unless absolute. An empty list would select nothing. An unreadable list or invalid entry would fail before any launch.

#### Built-in viewers and one-time tool selection

Built-in tools would use the same argument arrays as user-configured tools. A user definition with the same name would take precedence.

| Name | Viewer | Built-in `cmd` |
| --- | --- | --- |
| `vscode` | VS Code | `["code", "--wait", "--diff"]` |
| `vimdiff` | Vim | `["vim", "-f", "-d"]` |
| `bc` | Beyond Compare | `["bcomp"]` |
| `meld` | Meld | `["meld"]` |

- `--tool <name>` would override `diff.tool` for one run, as in `lore difftool --tool meld`. Lore reserves [`-t` for the global timing option](../../lore-client/src/cli/cli.rs).
- `--tool-help` would list built-in and user-configured names without detecting installed programs, opening a repository, or launching a tool.
- `-x <program>` or `--extcmd <program>` would run one executable with just the two file paths. For example, `lore difftool -x meld` would bypass both `diff.tool` and `difftool.meld.cmd`. This option would conflict with `--tool`.

All forms would use the same executable lookup and launch rules.

#### Prompts, file sizes, and exit codes

- With `difftool.prompt = true`, Lore would ask whether to open a pair, skip it, or quit before preparing that pair. `--prompt` and `-y` (`--no-prompt`) would override the setting for one run. If prompting is on, Lore would require an interactive terminal and refuse `--non-interactive`.
- The CLI could show logical file sizes before each comparison and in `--dry-run` output.
- `difftool.trustExitCode` would default to `false`. Setting it to `true` would stop the review at the first normal nonzero viewer exit and return that status. `--trust-exit-code` and `--no-trust-exit-code` would override the setting for one run.

## Compatibility

- **Wire format** — The remote wire format stays unchanged. One new read call and its pair event change the [local service message schema](../developing/decisions/00022-service-ipc-bitcode.md). A client and service on opposite sides of the change refuse relayed calls with `ServiceUnavailable` (32), in either direction ([ADR-00025](../developing/decisions/00025-service-version-compatibility.md)).
- **Client/server protocols** — No new remote RPCs or permissions. Old and new remote servers handle the same revision and content reads. Only the calling CLI runs the viewer, even when the local service handles the reads.
- **On-disk format** — No repository or store format changes. Both versions read the same data. Temporary files live outside Lore's stores.
- **CLI and public API** — The initial command is `lore difftool [--] [paths...]`. Existing commands and bindings keep their behavior. Lore returns 0 if the review finishes, including when there are no changes or a viewer reports a normal nonzero exit. Usage errors return 2. The CLI returns 1 for its own configuration, temporary file setup, permissions, cleanup, or process failures. Discovery and export errors retain their [Lore codes](../../lore-base/src/error.rs). Cancellation returns 33.
- **Library** — Following [Lore's API model](../explanation/system-design.md#61-the-api-is-the-primary-artifact), `lore_file_diff_pairs` and its `_async` form take optional paths. Each `FileDiffPair` event reports the action, the current revision's [hash signature](../glossary.md#hash-signature), and each side's [path relative to the instance root](../../lore-revision/src/change.rs). It marks a missing side as absent. Existing event tags and the size of [`lore_event_t`](../../lore-capi/lore.h) stay unchanged.
- **File export** — When the left side exists, the CLI resolves its original path against the instance root. It passes that absolute path, the revision signature, and a fresh temporary destination to the existing [`lore_file_write`](../../lore/src/file.rs) API. When the local service handles the call, it writes directly to that destination. No file contents travel through service events. The CLI owns viewer launches and cleanup.
- **Tool interface and configuration** — The [user configuration](../../lore-client/src/cli/config.rs) gains the `diff.tool` string and `difftool.<name>.cmd` string array. Older clients ignore these keys. The viewer receives the two trailing paths and inherits the caller's environment except for the [Lore credentials](#security-considerations). Temporary names can change between runs.

## Non-Functional Considerations

- **Concurrency** — The review holds no filesystem operation or [store lock](../developing/decisions/00024-store-locks-held-per-span-contain-the-repository-lock.md) while waiting for the viewer. Committing, syncing, or merging between pairs leaves the list of changes and the source revision fixed for this run. Lore [checks each working path](#security-considerations) before launch. The viewer sees the contents on disk when it opens the file. Run the command again to refresh the list.
- **Memory** — Lore keeps metadata for the selected pairs. [Matching staged moves](../../lore-revision/src/file/diff.rs) can also require metadata for all staged changes, even for a single path. File data in flight stays bounded independently of file size. The viewer controls its own memory.
- **Disk and latency** — Reviewing an edit to a 4 GiB stored file can require 4 GiB of temporary space in addition to any store cache. The viewer reads the working file in place. Lore removes the temporary copy before exporting the next one.
- **Statelessness** — No review state survives the command. Edits saved to working files, normal cache effects, and the user's settings persist.
- **Determinism** — Lore always presents the same set of discovered changes in the same order. Working-tree discovery depends on [file sizes and recorded modification times](../explanation/system-design.md#152-modification-tracking-on-the-tree) as well as content. Viewer output and temporary paths can vary. History stays unchanged.

## Migration Plan

For a service upgrade or rollback, run `lore service stop` and start the service with the matching client build if the handshake reports a schema mismatch. Direct clients need no transition. No repository data needs migration or rollback.

## Security Considerations

The viewer runs with the user's privileges and can modify working files. Read-only permissions on temporary files guard against accidental saves. They don't sandbox the viewer. Lore takes no tool settings from the repository and never passes a command through a shell.

On Windows, Lore rejects `.bat` and `.cmd` launchers to avoid [implicit shell execution](https://doc.rust-lang.org/std/process/index.html#batch-file-special-handling) (see the Rust documentation). If your only VS Code launcher is [`code.cmd`](https://github.com/microsoft/vscode/blob/main/resources/win32/bin/code.cmd), set `difftool.vscode.cmd` to a trusted native launcher that waits for the comparison to close, or choose another viewer.

For bare names, Lore trusts the caller's `PATH`. It searches absolute directories in order, skipping empty entries, relative entries such as `.`, and the current directory. Lore rejects relative executable paths such as `./meld`. It launches the resolved absolute path so the platform can't implicitly search the current directory. Use an absolute path if you don't trust the directories on `PATH`.

Lore removes the [global credentials](../../lore-client/src/cli/cli.rs) (`LORE_ACCESS_TOKEN` and `LORE_IDENTITY_TOKEN`) and [login credentials](../../lore-client/src/cli/commands/auth.rs) (`LORE_TOKEN` and `LORE_CLIENT_SECRET`) from the child environment.

The [exporter](../../lore-revision/src/file/write.rs) follows [repository links](../glossary.md#link) in the resolved revision to find the repository that holds the file. The [local store's trust rules](../developing/decisions/00059-a-command-reads-another-repository-by-id-through-the-instance.md) apply to cached content. The remote authorizes fetches for [each repository](../developing/decisions/00003-auth-tokens-for-sub-repos.md).

Before passing a working path to the viewer, the CLI checks that the path still names a regular file inside the working tree. It refuses path traversal, symbolic links, and junctions along that path. The viewer opens the path independently, so Lore can't prevent another process from replacing the file after the check. Lore creates temporary files exclusively in a fresh directory accessible only to the user's account. It never follows symbolic links or junctions when reading working files, writing exports, or cleaning up.

## Privacy Considerations

The viewer learns the file contents, temporary names, and absolute paths of any working files it opens. It may retain its own copies. The CLI shows paths to the caller. The remote sees ordinary content requests, which can reveal what the user chose to inspect. Lore sends no tool settings to the remote and adds no telemetry. A crash can leave private files behind. Removing them doesn't erase viewer history or backups.

## Risks and Assumptions

**Assumptions**

- A viewer can consume two standalone files — *invalidated if:* it needs the complete project directory to interpret either asset.
- The invoked process can stay alive while the viewer needs the files — *invalidated if:* the viewer detaches and offers no way for a wrapper to wait.

**Risks**

- A large pair exhausts temporary storage — *mitigation:* export only one stored file at a time and remove partial files on failure.
- A user edits a working file expecting a temporary copy — *mitigation:* label the working file before launch.

## Drawbacks

- A working file can change while you review it, so the viewer may show different contents from those Lore compared.
- A viewer that compares bytes alone can't distinguish an empty file from a missing side.
- Reviewing several files requires a separate viewer invocation for each pair.

## Alternatives Considered

### Keep manual exports

Users can run [`lore file write`](../reference/lore-cli-commands.md#lore-file-write) for each stored side. They still need to match paths across moves, supply missing sides, and clean up large files after a failure.

### Always open two temporary copies

Two read-only copies protect against accidental saves during review. They also require a full copy of the working file, separate it from related assets, and force you to reopen the original to save a fix.

### Feed the viewer the existing patch

This avoids temporary files for text viewers. A binary marker carries neither image, and a text patch omits unchanged regions the tool may need.

### Review only staged changes

[`lore diff`](../../lore-client/src/cli/commands/file.rs) has no `--staged` option. Filtering working-tree changes by staged path can give the wrong result. For example, the [working tree can contain a file at a path you staged for deletion](../../lore-revision/tests/unit/stage_intent.rs). A staged comparison should show the deletion even if the working file has new contents. A future LEP can define `--staged` for both `lore diff` and `lore difftool` so they share the same rules.

### Compare whole directories

[Beyond Compare](https://www.scootersoftware.com/v4help/quick_start.html) and [Meld](https://meldmerge.org/help/command-line.html) can show a whole change set in one window. Keeping related files together can also help a viewer open an asset that depends on other files. But keeping both directory trees until the viewer exits would break the one-pair disk space guarantee and complicate cleanup.

A future LEP can address space limits and cleanup for directory comparison. The CLI can reuse `lore_file_diff_pairs` to enumerate changes and `lore_file_write` to export stored versions into the two trees.

## Prior Art

Git's [`git difftool` documentation](https://git-scm.com/docs/git-difftool) describes editing in the viewer, named tools, `--tool-help`, a custom command with two paths, and settings for prompts and exit codes. Lore borrows the two-path interface and direct editing. The [follow-up features](#future-work) draw on Git's tool selection, prompt, and exit-code options.

## Unresolved Questions

Should `lore difftool` offer an optional `--read-only` flag that passes a read-only temporary copy of the working file to the viewer for that run?
