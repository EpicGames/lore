---
type: fix
---

- `lore-revision`: Fixed `lore repository create` and `lore repository clone` with `--vfs swfs`
  failing with "A shared store was supposed to exist" when the shared store they name does not
  exist yet. They now make the store, as they do for an instance of any other kind, so an SWFS
  instance can be created before any shared store exists for its remote, and with `--offline`,
  with `--local`, or for a repository with no remote.
- `lore-revision`: Fixed `lore repository create` and `lore repository clone` with
  `--use-shared-store` leaving a partial `.lore` directory when the shared store they name
  could not be made, so that a second attempt at the same path failed because a repository
  already existed there. The store is now made before anything is written at the path. A store
  made this way stays when the create or clone fails afterwards, and a later create or clone
  that names it uses it rather than making another.
