---
type: feature
---

- `lore-capi`: `lore_revision_tree_delete` and `lore_revision_tree_delete_async` stop when their
  cancel token is cancelled while they run in the calling process, until they start to remove: while
  the call waits for a `lore_revision_tree_commit` on the handle, while it waits for another delete
  or a move on the handle, for an add that restores a node below an added directory, or for an add
  or a modify that stages moves, and while it checks the entries and their subtrees. A stopped call
  removes nothing, reports each entry with `LORE_ERROR_CODE_CANCELLED` on its
  `LORE_EVENT_REVISION_TREE_DELETE_COMPLETE`, or one whose subtree check failed with that failure's
  code, and reports `LORE_ERROR_CODE_CANCELLED` on `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE` and
  `LORE_EVENT_COMPLETE`, or the code the call reports for such a failed entry where one did. Once it
  starts to remove, a call removes the whole batch and reports its own status whatever the token
  does. The handle stays usable.
