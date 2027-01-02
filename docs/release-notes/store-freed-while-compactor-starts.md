---
type: fix
---

- `lore-storage`: Fixed a local store that a process not retaining stores could keep in memory
  after a call, while the store's background compactor read where its last pass stopped.
