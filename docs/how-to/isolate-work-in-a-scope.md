# Isolate work in a scope

Every branch belongs to one [scope](../glossary.md#scope), set when the branch is created: the
scope of its parent, unless you name another. `lore branch info` shows the scope a branch is in,
and no command acts on it yet. Use this guide to create a scope, create branches in it, and rename,
archive, restore and purge it.

## Before you start

- A repository on a Lore Server that supports scopes. A server that predates scopes fails every
  `lore scope` command, and `lore branch create --scope`, as an unsupported operation. A branch
  whose first push reaches such a server lands in the default scope there, where it stays.
- Write access to the repository. Renaming and archiving a scope also need repository
  administration, or to be the user who created the scope. Purging a scope needs repository
  administration, whoever created it.

## Steps

1. **Create the scope.** The command prints the name and the ID of the new scope. The name
   `default` is reserved for the scope every repository has.

   ```bash
   lore scope create release-2
   ```

2. **Check the scope.** `lore scope info` shows a scope named by its name or its ID. Where the
   server keeps a causal lock store, it also shows the scope's live latest count: how many latest
   entries, tombstones and pending marks the lock store holds for the scope.

   ```bash
   lore scope info release-2
   ```

3. **Create a branch in the scope.** Name the scope by its name or its ID. The command asks the
   remote for the scope, so it needs the remote, and it refuses a scope the remote doesn't hold or
   an archived one before it creates the branch. It prints the scope the branch is in.

   ```bash
   lore branch create release-2-fixes --scope release-2
   ```

4. **Push the branch before the branches created off it.** The remote creates a branch on its first
   push. A branch that names no scope gets the scope of the nearest branch of its stack the remote
   holds, and keeps it. A branch pushed before its parent therefore skips the parent's scope.
   `lore branch info` shows the scope the remote assigned.

   ```bash
   lore push
   lore branch info
   ```

5. **Create branches off it.** A branch created without `--scope` inherits the scope of its parent,
   and `lore branch create` prints that scope. To leave the scope, name another one, such as
   `--scope default`.

   ```bash
   lore branch create release-2-hotfix
   ```

6. **Rename, archive or restore the scope.** These commands take the scope's ID, which
   `lore scope create`, `lore scope info` and `lore branch info` print. Archiving drops the
   scope's name and keeps its branches working, and `lore scope info` then finds the scope by its
   ID only. Creating the scope again with its ID restores it under a name, as
   `lore branch create --id` restores an archived branch, which `--scope` puts in the scope it
   names. The default scope can't be renamed or archived.

   ```bash
   lore scope rename <scope-id> release-2.0
   lore scope archive <scope-id>
   lore scope info <scope-id>
   lore scope create release-2.0 --id <scope-id>
   ```

7. **Purge the scope once nothing uses it.** Name the scope by its ID. Purging removes the scope's
   record, its name and the latest entries the lock store lists for it, and can't be undone. Locks
   held in the scope stay until they're released, concluded or expire. Archive every branch in the
   scope first: a live branch in the scope refuses the purge, which then leaves the scope archived.
   Archived branches don't refuse it. A purge that fails or stops part way also leaves the scope
   archived. After its check for live branches, the purge marks the scope. From the mark on, the
   scope can't be restored, and a restore of a branch into it, or a create off an archived branch
   in it, that checks the scope after the mark is refused: run the purge again to finish it. A
   restore or create that checked the scope before the mark can still put its branch in the scope,
   and that branch is left live in the removed scope. The server runs a purge to its end even when
   the command stops waiting for it, as at the server's request timeout, so a purge of a repository
   with many branches still completes; `lore scope info <scope-id>` reports that the scope isn't
   found once it's done. A purge checks the scope before each batch of entries it clears, so a
   purge whose scope another purge removed stops at its next batch and leaves the record of a scope
   created again with the ID. A batch already running when another purge removes the scope and the
   ID is created again can still clear an entry the new scope writes meanwhile, and a removal
   already running then can still release the new scope's name, so don't create the scope again
   with its ID while another purge of it may still run. On a DynamoDB lock store, whose scope
   listing can lag its writes, an entry written shortly before the purge can outlive it, and a
   scope created again with the ID then finds it. If another purge removes the scope and the
   ID is created again and archived while a purge checks for live branches, that purge purges the
   new scope, and a live branch in it that the check didn't see is left in the removed scope.
   Afterwards a branch in the purged scope can't be restored into it: a restore of the branch, or a
   branch created off it, must name another scope with `--scope`, and a push that would restore it
   fails with invalid arguments (exit code 3), naming the scope. The branch's work stays reachable
   by merging the branch by its ID (`lore branch merge <branch-id>`). The default scope can't be
   purged, and purging a scope that's already purged reports that the scope isn't found.

   ```bash
   lore scope purge <scope-id>
   ```

   The purged scope's ID is free again: `lore scope create <name> --id <scope-id>` creates a fresh
   scope with it, and the archived branches that name it can then be restored into that scope.

## Result

`lore branch info` on each branch of the release line shows the `release-2.0` scope.

## See also

- [`lore scope`](../reference/lore-cli-commands.md#lore-scope) and
  [`lore branch create`](../reference/lore-cli-commands.md#lore-branch-create) in the CLI command
  reference
- [Identity vs name](../explanation/system-design.md#93-identity-vs-name) in the system design, on
  how a branch gets its scope
