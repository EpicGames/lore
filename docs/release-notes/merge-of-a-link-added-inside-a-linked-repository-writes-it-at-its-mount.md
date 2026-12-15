---
type: fix
---

- `lore-revision`: Fixed `lore branch merge start` writing the files of a link the merged branch
  added inside a linked repository at that link's path from the root of the working tree as well as
  at its mount, where `lore status` then listed them as added. A `--dry-run` merge that adds a link
  no longer writes the linked files either.
