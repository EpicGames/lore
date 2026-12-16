---
type: feature
---

- `lore-capi`: `lore_revision_tree_add` and `lore_revision_tree_add_async` stop when their cancel
  token is cancelled while they run in the calling process: while the call waits for a
  `lore_revision_tree_commit` on the handle, while it checks the entries, and before the next entry
  it would add. A cancelled call adds no more entries, waits for the entries it started, which run
  to their end and report their own results, reports each entry it did not start with
  `LORE_ERROR_CODE_CANCELLED` on its `LORE_EVENT_REVISION_TREE_ADD_COMPLETE`, or one parented
  onto an entry that failed otherwise with that entry's code, and reports
  `LORE_ERROR_CODE_CANCELLED` on `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE` and
  `LORE_EVENT_COMPLETE`, the code the call reports for an entry that failed otherwise where one
  did, or `LORE_ERROR_CODE_INTERNAL` where none did and staging a moved directory fails. The tree
  holds exactly the entries reported added, never one without its parent, and the handle stays
  usable. A call that had started every entry reports its own status.
