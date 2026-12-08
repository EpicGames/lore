---
type: fix
---

- `lore-io`: Fixed `lore repository instance clone` failing on Windows ReFS and Dev Drive volumes
  with `Access is denied. (os error 5)` while probing how the instance can be cloned. An instance
  cloned there shares the source's data blocks, as on the other file systems that clone files.
