---
type: feature
---

- `lore-server`: `max_parallel_background_flushes` in `[immutable_store.local]` and `[mutable_store.local]` sets how
  many of the store's index groups' background flushes are written at once. Unset, it is `16`, and `0` removes the
  limit.
- `lore-server`: Each local store reports its background flushes:
  `lore.store.{immutable,mutable}.local.background_flush_waiting` and `background_flush_running` count the group
  flushes waiting for their turn and writing, `background_flush_wait` and `background_flush_duration` record how long
  each waited and ran, and `background_flush_group_count` and `background_flush_group_duration` count each group's
  flushes and record how long its last one ran, labelled by `group`.
