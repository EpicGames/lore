---
type: feature
---

- `lore`: `lore_revision_tree_modify` moves the pin of a link: an entry naming a link node moves
  every link of its linked repository in the revision tree to the revision the entry gives, each
  link keeping its branch and link flags and exposing the folder it exposed before, found again by
  path in the new revision. The revision's link list records the move, so a push, a new branch and
  `lore link list` follow the new revision. The call rejects a link with no row in the link list,
  a new or pinned revision the store does not hold, a revision that would link a repository into
  itself, and a revision where the path of the folder a link exposes is not a folder.
- `lore-capi`: A `lore_revision_tree_modify` that moves pins waits for a
  `lore_revision_tree_delete` or `lore_revision_tree_move` on the handle to end, and for an add or
  link add on the handle to add its links, and those calls wait for the pins to move. Cancelled
  while it waits, it moves no pin. Where another call adds, deletes or restores a link of the
  repository, or changes the pin, branch or link flags of one, after the call checked its entries
  and before the pin moves, the move fails with `LORE_ERROR_CODE_SLOW_DOWN`, which a caller can
  retry, and moves no link of that repository.
