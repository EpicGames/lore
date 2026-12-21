---
type: improvement
---

- `lore-server`: with the in-memory lock store, `lore scope info` counts a scope's latest entries
  and the files waiting for their backfill, and `lore scope purge` lists them, by reading only that
  scope's entries rather than every entry the store holds. The store uses a little more memory for
  each lock, each latest entry and each file waiting for its backfill.
