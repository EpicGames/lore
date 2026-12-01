---
type: improvement
---

- `lore-revision`: A Lore service mounts up to 64 SWFS instances at once, up from eight. `lore repository create`
  and `lore repository clone` refuse an SWFS instance past that.
- `lore-revision`: The limit is deliberately below the 256 mounts the `EpicVFS` 0.48.0 driver attaches. Each
  mounted SWFS instance keeps its own threads and memory in the Lore service for as long as it is mounted, whether
  or not it is in use, so a large number of mounts slows the service and the machine. The limit stays at 64 as a
  guard until it can be configured.
