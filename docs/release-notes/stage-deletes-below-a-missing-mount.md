---
type: fix
---

- `lore-revision`: Fixed `lore stage` of two or more deleted files below one link mount whose folder
  is missing from disk, as in a bare clone: `lore --force stage` left the deletions out without a
  word, so the commit kept the files, and `lore stage` failed with `Invalid path`. Each named file
  is now staged as deleted from the linked repository.
