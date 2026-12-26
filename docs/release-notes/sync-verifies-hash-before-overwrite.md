---
type: fix
---

- `lore-revision`: Fixed `sync` silently overwriting or deleting locally modified files when the edit kept the same file size and recorded modification time. Verification now confirms content by hash before replacing, deleting, or moving a file whose initial check trusted only size and modification time.
