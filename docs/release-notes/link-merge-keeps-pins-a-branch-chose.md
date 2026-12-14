---
type: fix
---

- `lore-revision`: Fixed a branch merge merging the repository of a following link whose pin a
  branch chose, as `lore link update --pin` to an older revision or to another branch's revision
  does, into a linked revision neither branch chose, which `lore push` then refused. Where both
  branches changed such a pin, the merge holds the link's row as a conflict for
  `lore branch merge resolve mine|theirs` and writes no linked revision. A link the merged branch
  re-added with branching disabled merges as a row too. The link is reported skipped with the new
  reason `4` (pin chosen).
- `lore-revision`: Fixed a pin rolled back on one branch being undone by a merge of a branch that
  left the link.
- `lore-revision`: Fixed a branch merge landing a link the merged branch adds to a repository whose
  pin a branch chose at a pin the other links to it don't hold. It lands at the target's pin where
  the merged branch left the other links, and the merge is refused otherwise, as it is where a
  branch chose the pin of only some links to the repository.
- `lore-revision`: Fixed `lore branch merge start --link` merging into a link pinned to a revision
  of another linked branch, which it now refuses.
