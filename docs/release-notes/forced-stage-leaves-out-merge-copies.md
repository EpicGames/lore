---
type: fix
---

- `lore-revision`: Fixed a commit after a conflicted merge failing at random with "No such file or
  directory" on a `~mine` merge copy, or holding the copy in the merge commit while removing it
  from the working tree, after `lore --force stage` reached the copy. While a merge conflict is
  staged at a path, no stage adds a file named as its `~base`, `~mine` or `~theirs` merge copy,
  forced or not, and the merge commit removes the copies.
- `lore-revision`: `lore stage move` refuses to move a file onto the name of a merge copy of a
  path whose merge conflict is staged.
- `lore-revision`: A file or directory named with a `~base`, `~mine` or `~theirs` suffix, with no
  merge conflict staged beside it, is an ordinary one: `lore --force stage` takes it, `~base` and
  `~theirs` ones included, and `lore stage` takes an edit of a committed one.
