---
type: fix
---

- `lore-revision`: Fixed a failed read of one side's history, while finding the base revision of
  two revisions whose histories split, cutting short the storing of the other side's history it
  had read. This affected merges, a sync that merges, and diffs between branches. Each side's read
  now finishes before the failure is reported.
