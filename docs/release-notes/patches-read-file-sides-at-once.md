---
type: improvement
---

- `lore-revision`: The patches of `lore file diff`, `lore revision diff --file-diff` and `lore branch diff
  --file-diff` read the sides of a file at the same time, and a three-way patch of a change only one branch makes
  reads two sides rather than three.
