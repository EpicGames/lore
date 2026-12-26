---
type: fix
---

- `lore-revision`: Fixed `lore branch merge`, `lore sync` of divergent history,
  `lore push --fast-forward-merge`, `lore revision cherry-pick` and `lore revision revert` of
  changes to 10,000 paths or more also recording the current branch's own changes in the new
  revision, so that `lore file history` listed it as a revision of those files. Fixed
  `lore branch diff`, and the server's 3-way revision diff, of a branch that changes 10,000 paths
  or more also listing the changes of the branch it's compared with.
