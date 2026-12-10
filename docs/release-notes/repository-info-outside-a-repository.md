---
type: fix
---

- `lore`: Fixed `lore repository info` without a URL, and `lore repository info --local`, run in
  a folder that holds no repository, failing with `Invalid repository path` or
  `Failed to open repository` and exit code 255. Both report `Repository not found: <folder>`
  with exit code 89, as `lore status` does.
