---
type: feature
---

- `lore-client`: `lore scope purge <id|name>` removes a scope permanently: its record, its name and
  every latest entry the lock store holds for it, tombstones and pending marks included. It's
  refused for the default scope and while a live branch is in the scope, and a purge that a live
  branch refuses, or that fails or is interrupted part way, leaves the scope archived; purging it
  again finishes it. Once a purge has passed its check for live branches, the scope can't be
  restored, and a restore during the purge before that point makes the purge refuse with nothing
  cleared. Of two purges of one scope at once, the one that finds the scope removed by the other
  stops before it clears its next batch of entries or removes anything, so it clears nothing more
  of a scope created again with the ID and leaves its record. Purging a scope that's already
  purged, as a retry after a lost answer does, reports that the scope isn't found. A purged scope's
  ID can create a fresh scope with `lore scope create <name> --id <id>`, and the archived branches
  that name it can then be restored. Purging needs `owner` or `admin` on the repository, or
  `write` on a server without authentication; the scope's creator alone can't purge it. `lore scope
  info` prints the scope's live latest count, how many latest entries, tombstones and pending marks
  the lock store holds for it, where the server has a causal lock store, and its `--json` output
  carries the count in a `scopeLiveLatest` event.
- `lore-server`: the `lore.repository.v1.RepositoryService.ScopePurge` RPC, the
  `live_latest_count` request field of `ScopeGet`, and the optional `live_latest_count` of
  `ScopeGetResponse`, which a server with a causal lock store fills only when the request sets
  the field. A server without a causal lock store purges a scope's record and name alone, and
  reports no count. `scope.lifecycle` counts a completed purge under the verb `purge`, and a purge
  that archived a live scope and then stopped under the verb `archive`.
- `lore-server`: a branch create that names no scope is refused with `FAILED_PRECONDITION` where
  the branch would be in a purged scope: the restore of an archived branch whose scope was purged,
  and a new branch whose parent is an archived branch in a purged scope. A create while a purge
  runs can still put a branch in the scope being purged. A branch in a purged scope stays
  reachable by merging it by its ID.
- `lore`: `lore_scope_purge` and `lore_scope_purge_async` in the C API, which send
  `LORE_EVENT_SCOPE_PURGE` with the purged scope's ID, and `LORE_EVENT_SCOPE_LIVE_LATEST`, which
  `lore_scope_info` sends after `LORE_EVENT_SCOPE_INFO` where the remote reports a live latest
  count.
