---
type: feature
---

- `lore-capi`: `lore_revision_tree_move` and `lore_revision_tree_move_async` stop when their cancel
  token is cancelled while they run in the calling process, until they move their first node: while
  the call waits for a `lore_revision_tree_commit` on the handle, while it waits for another move or
  a delete on the handle, for an add that restores a node, or for an add or a modify that stages
  moves, and while it checks the entries. A stopped call moves nothing and reports
  `LORE_ERROR_CODE_CANCELLED` on each entry's `LORE_EVENT_REVISION_TREE_MOVE_COMPLETE`, on
  `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE` and on `LORE_EVENT_COMPLETE`. Once its first entry
  applies, the apply runs to its end: the call moves the whole batch and reports its own status
  whatever the token does, so a cancel never leaves a batch half moved. The batch, the nodes
  below each moved node and the nodes below each directory whose move the call stages bound that
  stretch, so a large batch can take longer than the 10 seconds `lore_shutdown` waits for calls.
  The handle stays usable.
