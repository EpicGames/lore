---
type: improvement
---

- `lore-revision`: Repeated lookups in wide directories scale linearly rather than quadratically across merges, syncs, and other batch operations, at the cost of a bounded in-memory per-directory index (up to ~20 MiB per active `State`); merging 100,000 files into one directory takes ~0.35 s instead of ~193 s.
