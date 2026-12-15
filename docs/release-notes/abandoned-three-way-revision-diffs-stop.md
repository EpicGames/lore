---
type: fix
---

- `lore-server`: Fixed a thin-client 3-way `RevisionDiff` that kept running after its client
  cancelled it, disconnected, or its deadline passed. The server now stops the diff soon after any
  of these happens.
- `lore-revision`: Fixed `BranchDiff` and branch-push merges that kept running after their request
  was cancelled when one side replaced a file's ID.
