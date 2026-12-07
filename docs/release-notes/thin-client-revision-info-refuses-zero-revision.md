---
type: fix
---

- `lore-server`: Fixed the thin client's `RevisionInfo` RPC failing with `INTERNAL` when the query
  names no revision: the latest of a branch with no revisions, or an empty or all-zero signature.
  It now answers `INVALID_ARGUMENT`, as `RevisionTree` does.
