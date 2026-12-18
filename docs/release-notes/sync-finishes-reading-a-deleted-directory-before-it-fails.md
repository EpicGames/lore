---
type: fix
---

- `lore-revision`: Fixed `lore sync`, `lore branch switch` and `lore branch merge` reporting a
  failed comparison of a file in a directory they delete while their read of that directory went
  on. They finish that read before they report the failure.
