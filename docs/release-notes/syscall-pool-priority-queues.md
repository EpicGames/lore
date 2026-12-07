---
type: improvement
---

- `lore-io`: `lore clone` loads the revision's tree, and the indexes of the immutable and mutable
  stores, ahead of its other file operations, and runs reads and the writes of large files ahead of
  other writes, except that the oldest other write runs first once it has waited more than 24 times
  as long as the oldest of them. Every command loads the stores' indexes first and runs its reads
  ahead of its writes in the same way.
