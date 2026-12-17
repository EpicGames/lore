---
type: feature
---

- `lore-capi`: `lore_revision_tree_commit` and `lore_revision_tree_commit_async` stop when their
  cancel token is cancelled while they run in the calling process, until they start to free and
  write the tree: while the call waits for another call on the handle to end, while it reads the
  branch from the remote, while it checks the staged tree, and right before it starts to free and
  write. A stopped call commits nothing and reports `LORE_ERROR_CODE_CANCELLED` on
  `LORE_EVENT_REVISION_TREE_COMMIT_COMPLETE` and `LORE_EVENT_COMPLETE`, and the handle keeps its
  tree and its pending metadata, so the same commit can be made again. A call stopped once it held
  the handle leaves the upload choice it resolved on the handle, as a rejected commit does. Once it
  starts to free and write, a call commits, or fails as it does with no cancel, and reports its own
  status whatever the token does, so a cancel never leaves a tree frozen part way. The staged
  changes bound that stretch, so a large commit can take longer than the 10 seconds
  `lore_shutdown` waits for calls. The handle stays usable.
