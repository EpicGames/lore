---
type: improvement
---

- `lore-storage`: Reads no longer cause background index writes in the local store. The access
  times reads record are saved with the next change to the same part of the index, or by the flush
  at the end of a command or when a storage handle closes.
