---
type: feature
---

- `lore`: `lore_revision_tree_link_update` sets the revision, the branch and the link flags of the
  linked repository of each link a batch names, on every link of that repository in the revision
  tree, each exposing the folder it exposed before, found again by path in the new revision. It
  makes the checks and waits `lore_revision_tree_modify` makes for a link, and fails as it does
  where another call changes a link of the repository after the checks. Each entry reports on
  `LORE_EVENT_REVISION_TREE_MODIFY_COMPLETE` and the call on
  `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE`.
