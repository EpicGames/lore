---
type: fix
---

- `lore-revision`: Fixed `lore file diff --diff3 --target` and the patches of `lore branch diff --file-diff` failing
  on a file one side moves, or moves the directory of, where the other side edits or deletes it, and `lore file diff
  --diff3 --target` failing on a file both sides move alike. An edit gets the patch of the edit where the move put the
  file, and a delete the patch of its merge into the moved file.
- `lore-revision`: Fixed `lore file diff` and the patches of `lore revision diff --file-diff` and `lore branch diff
  --file-diff` failing on a directory renamed in case only.
- `lore-revision`: Fixed `lore branch diff --file-diff --auto-resolve` sending, for a file both branches move to one
  path and edit, the patch of the source branch's side with a move header rather than the patch of the merge.
- `lore-revision`: Fixed `lore file diff --diff3` sending `Binary files differ` for a binary file both revisions
  change to the same content, which merging leaves as it is, as `lore branch diff --file-diff` leaves it out. Neither
  sends it any longer for a binary file whose executable bit alone the side merged in changes (the source branch, or
  `--target`) while the other side edits it, since the merge keeps the other side's content.
