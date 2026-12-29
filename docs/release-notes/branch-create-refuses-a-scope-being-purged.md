---
type: fix
---

- `lore-server`: Fixed a branch create that names no scope putting the branch in a scope a purge
  has marked, while the purge runs or after it stopped part way. The restore of an archived branch
  that keeps such a scope, and a new branch whose parent is an archived branch in such a scope, are
  refused with `FAILED_PRECONDITION`, as for a purged scope. A create that checks the scope before
  the purge marks it can still put its branch in the scope.
