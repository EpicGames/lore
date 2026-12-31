---
type: breaking
---

- `lore-client`: Against a server that serves causal locks, each line of `lore lock query` ends with
  when the lock expires, ` until ` and a date, after the branch's ID. A script that reads the ID as
  the rest of the line stops at ` until `.
- `lore-capi`: `lore_lock_file_query_event_data_t` ends in a new field, `expires_at`, when the lock
  expires, so the structure grows: recompile against the new `lore.h`. It's zero on a server that
  doesn't serve causal locks.
