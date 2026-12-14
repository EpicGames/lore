---
type: fix
---

- `lore-revision`: Fixed an `mtime-probe` file sometimes being left in the `.lore` directory, or in a virtual instance's external directory, after a command that records modified times waited for the filesystem's clock and gave up before it moved on.
