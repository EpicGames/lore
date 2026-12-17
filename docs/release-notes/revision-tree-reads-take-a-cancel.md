---
type: feature
---

- `lore-capi`: `lore_revision_tree_load`, `lore_revision_tree_resolve_path`,
  `lore_revision_tree_list_children`, `lore_revision_tree_node_info`, `lore_revision_tree_info`,
  `lore_revision_tree_node_path` and `lore_revision_tree_metadata_get`, and their `_async` forms,
  stop when their cancel token is cancelled while they run in the calling process. A load stops
  while it waits for the connection to the remote and before it loads a revision other than `0`,
  and then opens no handle. The other calls stop while they wait for a `lore_revision_tree_commit`
  on the handle and before they read the tree or the revision's metadata, and report
  `LORE_ERROR_CODE_CANCELLED` on their own terminal event, a metadata get on each entry. A listing
  also stops before each next child, and a listing stopped part way reports no more children. Every
  stopped call completes with `LORE_ERROR_CODE_CANCELLED`. A read already under way, such as a
  fetch from the remote, finishes first. Apart from a connection to the remote that a stopped load
  waited for, which later calls use, a cancel changes nothing a later call can observe, and the
  handle stays usable. A metadata get without `include_revision` reads only the handle and runs to
  its end.
