---
type: fix
---

- `lore-revision`: Fixed `lore status` during a merge leaving out conflicts in linked repositories:
  files in conflict inside a link the merge adds, which `lore branch merge conflicts list` also
  left out, and links whose row both branches changed. Status now lists them as conflicts, each
  link at its mount.
