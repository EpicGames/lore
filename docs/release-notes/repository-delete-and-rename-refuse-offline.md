---
type: fix
---

- `lore-revision`: Fixed `lore repository delete`, `lore repository rename`,
  `lore_repository_delete`, and `lore_repository_rename` contacting the remote and deleting or
  renaming the repository there when `--offline` (or `offline` in `lore_global_args_t`) is set.
  They now fail with error code 111 (no remote) before contacting the remote, leaving the
  repository unchanged.
