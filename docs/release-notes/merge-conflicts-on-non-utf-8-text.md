---
type: fix
---

- `lore-revision`: Fixed a branch merge replacing a byte that is not valid UTF-8 with U+FFFD in a
  text file that both branches changed, where the byte lay past the first 4 KiB of the file. The
  merge reported no conflict and committed the altered file. It now reports a conflict and leaves
  the file as it is on the target branch.
