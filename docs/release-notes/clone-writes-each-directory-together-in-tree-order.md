---
type: improvement
---

- `lore-revision`: `lore clone` writes the files of each directory together, in depth-first tree
  order, and may write a file larger than 4 MiB ahead of its directory. Cloning a 505 GiB tree of
  2.8 million files to NTFS took about 2.5% less time, with about 0.3 GiB less peak memory. A dry
  run takes about 40% less time, with about 60 MiB more peak memory. Cloning with root files is
  unchanged.
