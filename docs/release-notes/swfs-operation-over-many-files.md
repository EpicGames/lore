---
type: improvement
---

- `lore-revision`: An SWFS operation no longer reads back the content of each file it wrote from
  the store. It fetches only the fragments the store lacks, so `lore clone --vfs swfs` of a
  repository whose content the shared store holds reads none of it.
- `lore-revision`: The root block of a state with no revision stays in memory once read, instead
  of being built again by every read.
- `lore-revision`: A filter keeps the verdict of every directory it folds on the way to the one
  asked about, so the files of a deep directory no longer fold the directories above it again.
- `lore-revision`: An SWFS operation that wrote many files, as a clone, takes less time between
  its last file and the end of the operation: it resolves the paths it wrote in sorted order,
  each from the directory it shares with the one before, and sorts them and asks the view of
  them on several threads.
