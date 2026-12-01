---
type: fix
---

- `lore-server`: Fixed a repository whose metadata held no `description`, which a caller with
  write access can store, being read as missing: repository lookups answered not found, a
  repository create of its ID under another name replaced its metadata, `unmergeable` and
  `creator` included, and a creator's change of branch protection failed with an internal error.
  A `description` that's absent, or isn't UTF-8, reads as empty.
- `lore`: `lore repository info` and `lore clone` read such a repository with an empty
  description, where they failed.
