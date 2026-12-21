---
type: fix
---

- `lore`: Fixed `lore_revision_tree_add` and `lore_revision_tree_link_add` adding a link at another
  revision than the other links of its repository where another call on the handle linked the
  repository at another revision after the add checked its entries: both calls succeeded, and
  `lore_revision_tree_commit` then failed. Where another call on the handle adds, deletes or
  restores a link of the repository, or changes the pin, branch or link flags of one, after the add
  checked its entries, the add fails its entries of that repository with
  `LORE_ERROR_CODE_SLOW_DOWN`, which a caller can retry, and adds no link of it, even where both
  calls link the repository at one revision.
