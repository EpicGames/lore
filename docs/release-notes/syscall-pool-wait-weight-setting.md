---
type: feature
---

- `lore-io`: `LORE_IO_POOL_WAIT_WEIGHT` sets how many times as long as the oldest read or large
  file's write the oldest waiting write must have waited before the syscall pool takes it first, as
  a whole number from 1 to 100. Unset, it is 24. An unusable value is reported and the default is used.
