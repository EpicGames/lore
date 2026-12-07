---
type: fix
---

- `lore-revision`: Fixed `lore branch protect` and `lore branch unprotect` reporting success while leaving the branch unchanged on the server when run with `--offline` or when the remote cannot be reached. Both now fail with `NoRemote` (111) under `--offline` and fail with the connection error when the remote cannot be reached, leaving the branch unchanged.
