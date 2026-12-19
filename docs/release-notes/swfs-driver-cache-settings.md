---
type: feature
---

- `lore-revision`: The `[service.swfs]` table of the user-level `config.toml` takes five more
  keys for what each mount asks of the SWFS driver: `driver_cache_mb` and
  `driver_cache_idle_minutes` for how much file data the driver keeps and for how long once the
  mount is idle, `driver_listing_cache_mb` and `driver_listing_idle_seconds` for the same of
  directory listings, and `mapped_write_notify_ms` for how often Lore is told of writes through a
  memory-mapped view. Each is `0` when unset, which leaves the driver as it was.
