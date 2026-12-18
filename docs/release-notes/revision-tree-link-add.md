---
type: feature
---

- `lore`: `lore_revision_tree_link_add` adds a batch of links to a loaded revision tree, each
  with the revision it pins, the branch of the linked repository it follows, its link flags and
  the folder of the linked repository it exposes, and records each in the links of the revision.
  Every link of one repository pins the same revision and follows the same branch with the same
  flags. Each entry reports on `LORE_EVENT_REVISION_TREE_ADD_COMPLETE` and the call on
  `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE`, as for `lore_revision_tree_add`.
- `lore-capi`: A `lore_revision_tree_add` or `lore_revision_tree_link_add` that adds links waits
  for the handle's moves permit before it adds them, and stops there when its cancel token is
  cancelled, adding no link. A `lore_revision_tree_delete` or `lore_revision_tree_move` waits for
  such a call as it waits for another delete or move on the handle. A link whose record cannot be
  written, or whose restore fails part way, stays in the tree though its entry reports the failure,
  so after a cancel the tree holds exactly the entries reported added only where no entry failed
  otherwise.
