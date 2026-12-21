---
type: improvement
---

- `lore-storage`: In-memory stores take memory in proportion to the data they hold, so one that
  holds little data uses little memory. That covers, among others, instances made by cloning with
  `lore clone --no-tracking`, the storage handles `lore_storage_open` opens with `in_memory`, the
  revision tree handles over them, and calls made with the `in_memory` of `lore_global_args_t`.
