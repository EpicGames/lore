---
type: feature
---

- `lore-revision`: `lore branch merge start` merges the files one branch changed, added or deleted
  in a folder that the other branch replaced with an auto-following link into the linked repository
  at the revision the link lands at, instead of stopping on a conflict at the mount. A file both sides changed is a
  conflict inside the link, which `lore branch merge resolve mine|theirs` settles, the folder's
  side taken from the folder. A deleted or moved folder, a link with auto-follow off, and
  cherry-picks and reverts still conflict at the mount, as does a folder whose changed file the
  merge of the linked repository it brings in doesn't take from the merged branch.
