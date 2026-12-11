---
type: fix
---

- `lore-revision`: Fixed `lore repository create` reporting an invalid repository name, such as
  `local?draft`, as an internal error (exit code 255). It now fails with invalid arguments
  (exit code 3), as `lore repository rename` already did.
- `lore-revision`: Fixed repository commands reporting a malformed repository URL, such as
  `lores://host/` with no repository name, as an internal error (exit code 255). They now fail
  with invalid arguments (exit code 3).
