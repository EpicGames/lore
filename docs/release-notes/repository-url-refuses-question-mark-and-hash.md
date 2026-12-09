---
type: fix
---

- `lore-revision`: Fixed `lore repository create`, `info`, `delete`, `rename`, `lore clone` and
  `lore link add` silently dropping a `?` or `#` and everything after it from a repository URL,
  which created, opened, cloned, linked, deleted or renamed a repository other than the one named. A repository
  URL with a `?` or `#` is now refused with an invalid arguments error that names the character.
- `lore-revision`: Fixed `lore clone --force` with a malformed repository URL removing the existing instance
  before refusing the URL.
