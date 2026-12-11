---
type: improvement
---

- `lore-revision`: `lore branch merge start`, and `lore branch merge into` for the links of the
  repositories it brings in, work out the merges of different linked repositories at once, and
  work out the merge of a repository linked at several paths of one repository once for all of
  them, checking each path against the working tree on its own. A merge in a repository with many
  links waits for each linked repository's fetches beside the others' rather than after them. The
  merge results are the same.
