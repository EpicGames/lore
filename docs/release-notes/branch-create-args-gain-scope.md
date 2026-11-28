---
type: breaking
---

- `lore-capi`: `lore_branch_create_args_t` gains `scope`, the ID or the name of the scope to create the branch in, empty
  for the scope the branch inherits. The struct grows by the field: a caller compiled against an earlier `lore.h`, and
  each language binding, rebuilds against the new layout. A zeroed `scope` creates the branch in the scope it
  inherits, as before.
