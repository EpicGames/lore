---
type: improvement
---

- `lore-revision`: `lore revision history` and `lore revision find`, and their C API calls, are
  faster on a long line of history the local store lacks, as are the checks of `lore sync`,
  `lore branch merge`, `lore revision restore` and `lore status` against the remote's history.
  `lore revision history` no longer waits on the remote for each revision it lists, and
  `lore revision find number` from the branch latest reads the line from the local store, and
  where the store lacks it, asks the remote once rather than reading each revision in between.
