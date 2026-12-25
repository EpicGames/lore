---
type: fix
---

- `lore-revision`: Fixed `lore branch merge`, `lore sync` of divergent history,
  `lore revision cherry-pick`, `lore revision revert` and `lore push --fast-forward-merge` missing,
  in some cases, the rename of a file that the branch merged into got from an earlier merge,
  cherry-pick or revert, whether that branch made the rename or merged it in. An edit from the
  other branch conflicted with a delete instead of following the rename, a delete merged with no
  conflict, and the fast-forward merge declined the push. `lore branch diff` and `lore diff --diff3`
  showed the same conflicts, and still do under a view that leaves out the file's new path, as
  `lore branch diff` does for a path that leaves it out.
  The fast-forward merge runs on the server, so its fix needs a server with this change.
- `lore-revision`: Fixed `lore branch merge restart`, `lore revision cherry-pick restart` and
  `lore revision revert restart` under a view reporting a conflict against a delete where the
  command they restart had followed a file's move to a path the view leaves out.
