---
type: breaking
---

- `lore-capi`: `lore_lock_file_acquire_args_t` gains `branch_from`, the branch whose locks for the
  caller the acquisition moves, so the structure grows: recompile against the new `lore.h`, and leave
  the field empty for the earlier behaviour.
