---
type: fix
---

- `lore-revision`: Fixed `lore file history` of a file a merge brings back from the merged branch,
  such as a file of a directory one branch renamed and the other deleted, which could list only
  the file's add and leave out the merged branch's rename. The fix applies to revisions committed
  from this release on.
- `lore-revision`: Fixed `lore file audit` of a file at the revision that adds it, by a commit, a
  merge, a cherry-pick, a revert, a restore or `lore_revision_tree_commit`, which could attribute
  the lines it shares with a file deleted earlier to the revision that wrote them into the deleted
  file, or fail or report `binary-in-history` because of what the deleted file's node held.
  `lore file audit` no longer attributes such lines to the deleted file's revisions. For a file a
  revision records as added without a merge, this holds in revisions committed before this release
  too, where the revision's record of its changes can be read; for a file a merge, a cherry-pick or
  a revert added, it holds from this release on.
