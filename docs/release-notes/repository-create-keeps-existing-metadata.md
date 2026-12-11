---
type: fix
---

- `lore-server`: Fixed a repository create of an existing repository's ID under another name
  replacing that repository's metadata, its creator, description, unmergeable list and
  application keys, when reading the metadata failed transiently or when the repository's name
  mapped to another repository. The create now fails, with `ALREADY_EXISTS` where the metadata can
  be read, and leaves the repository as it is. A create under the repository's own name whose
  mapping is stale, pointing at an ID without metadata or at a repository of another name, now
  answers the repository and takes the name instead of replacing the metadata and adding a default
  branch. A create that races another create of the same ID keeps the metadata the other stored:
  it answers that repository when the other used the same name, and fails otherwise.
