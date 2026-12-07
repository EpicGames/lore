---
type: fix
---

- `lore-revision`: Fixed `lore unstage` dropping an unstaged file move when the file's content matches its current revision. A later commit keeps the file at its committed path and leaves the move in the working tree as an unstaged change.
