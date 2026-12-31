---
type: fix
---

- `lore-revision`: Fixed `lore file history` and `lore file audit` of a file after a `lore sync` that
  merges divergent history, where the sync leaves the file as the remote had it. When two users merged
  the same branch and one of them synced, the history could leave out the edit, rename or mode change
  the branch brought, and list only what came before it. The same happened to an edit the remote
  branch made and undid, and after `lore commit --force` of changes staged on an earlier revision. The
  file's history is now the one the remote had, so a local edit that was undone before the sync isn't
  listed. The fix applies to revisions committed from this release on: a revision already pushed keeps
  its history. A sync that brings in many changed files and merges them also takes less time.
