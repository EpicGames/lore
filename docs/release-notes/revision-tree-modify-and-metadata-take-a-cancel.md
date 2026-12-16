---
type: feature
---

- `lore-capi`: `lore_revision_tree_modify`, `lore_revision_tree_metadata_set` and
  `lore_revision_tree_metadata_clear`, and their `_async` forms, stop when their cancel token is
  cancelled while they run in the calling process. Each stops while it waits for a
  `lore_revision_tree_commit` on the handle, and then changes nothing and reports every entry with
  `LORE_ERROR_CODE_CANCELLED`. A modify also stops while it checks the entries, and then changes
  nothing either, and before the next entry it would rewrite. A modify stopped there rewrites no
  more entries, lets the entries it started finish and report their own results, and reports each
  entry it did not start with `LORE_ERROR_CODE_CANCELLED`. Unless an entry failed otherwise or the
  modify reports `LORE_ERROR_CODE_INTERNAL`, the tree then holds exactly the entries reported
  rewritten, as after the same modify made with only those entries, so a caller finishes the batch
  by rewriting the entries reported cancelled. A metadata set or clear that holds the handle
  applies its whole batch. A stopped metadata set or clear reports `LORE_ERROR_CODE_CANCELLED` on
  `LORE_EVENT_REVISION_TREE_BATCH_COMPLETE` and `LORE_EVENT_COMPLETE`. A stopped modify reports
  there the code the call reports for an entry that failed otherwise where one did,
  `LORE_ERROR_CODE_INTERNAL` where none did and it failed to record a move of a directory moved on
  the handle, or `LORE_ERROR_CODE_CANCELLED` otherwise. The handle stays usable.
