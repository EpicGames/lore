---
type: fix
---

- `lore-revision`: Fixed `lore sync` losing files on a case-sensitive file system when it renames
  a directory only in case onto an untracked directory under the new spelling. Without `--force`,
  a sync that would replace an untracked file there holding neither the content of the file it
  replaces it with nor the content the revision puts there, or that meets an untracked directory
  at a file's path, now fails before it moves anything; it used to succeed and remove the
  directory, a tracked file and the untracked files with it. The same holds for `lore branch
  merge` and `lore revision cherry-pick`. With `--force`, the revision's files replace the ones
  of other content, the other untracked files stay, and no old spelling is left behind.
  `lore sync --forward-changes` leaves such a rename undone, the tracked files under the old
  spelling and the untracked files as they are, as it does for every change that would replace
  local work.
- `lore-revision`: Fixed `lore sync --force` leaving the old spelling of a file beside the new one
  on a case-sensitive file system when it renames the file only in case onto an untracked file of
  other content.
- `lore-revision`: Fixed `lore sync --force` leaving the revision's files under the old spelling
  when it renames a directory only in case onto an untracked directory under the new spelling
  that holds a directory at a file's path. The sync removes that untracked directory with the
  entries in it and renames the old spelling to the new one.
- `lore-revision`: Fixed `lore sync` and `lore stage --case keep` moving part of a directory when
  they merge two spellings of it on a case-sensitive file system and the merge is refused, as it
  is for a file both spellings hold with other content. A refused merge now moves nothing.
