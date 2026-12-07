---
type: feature
---

- `lore-server`: A composite immutable store can stop writing to its local tier while the
  volume that holds the tier runs short of free space. Set
  `[immutable_store.composite] local_cache_min_free_bytes` to the free space below which reads,
  puts and copies stop being written to the local tier. They are still answered and stored
  durably. Writes start again once free space reaches the threshold plus a tenth. The reading is
  the one `[server.local_store_monitor]` takes, so the monitor must be on. Writes that peers send,
  such as replicated puts, are not stopped. Each write turned away
  is counted in `urc.store.immutable.composite.local.caching_total` with `success` false and
  `outcome` `low_space`, and the `urc.store.immutable.composite.local.caching_enabled` gauge
  reports whether writes were on at the last write checked.
- `lore-server`: The local store disk space monitor checks every 10 seconds by default, in place
  of every 30.
