---
type: fix
---

- `lore-storage`: Fixed `lore repository gc` sometimes finishing without evicting or compacting
  anything when other work in the same process, such as the service's mounts or its background
  collection, was using the store as the collection started. The command now waits for the store
  until it is cancelled or the store's collection is stopped, as when Lore shuts down. Background
  collection still skips a store that is in use and runs again later.
