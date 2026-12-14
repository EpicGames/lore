---
type: fix
---

- `lore-revision`: Fixed a diff between two revisions stopping a write into the local store part
  way where fetching the node blocks the revisions differ in failed. The diff waits for those
  writes to end.
