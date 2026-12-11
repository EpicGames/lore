---
type: fix
---

- `lore-revision`: Fixed `lore file info` for a path inside a link reporting another file of the
  parent repository, or no file. It reports the size, mode, context, hash, local comparison and
  file metadata of the file the linked repository holds there, under the path given. A directory
  inside a link and the link mount itself report the size on disk below them with `--local`, and
  `--filtered` counts what the view admits in the linked tree, also below a directory holding a
  mount, which failed for a link of a subdirectory. A view rule naming a mount as a directory now
  applies to it. A mount of a repository the caller may not read counts as files the repository
  does not track with `--local`, which the ignore file filters, and as nothing with `--filtered`.
