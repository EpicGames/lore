---
type: fix
---

- `lore-revision`: Fixed `lore file history` of the path a file was renamed from on the local side
  of a sync's merge of divergent history reporting the file deleted, for a file that came in from
  the other side through an earlier merge or was moved onto a deleted file's path. Fixed the
  history a sync's merge of divergent history records, and the history `lore branch merge`,
  `lore branch merge into`, `lore push --fast-forward-merge` and `lore_revision_tree_commit` with a
  second parent set (`parent_other`) record from the merged branch, which dropped the history of a
  file renamed or moved on one side, or recorded the merged branch's edits of it on another file at
  the path the file left.
- `lore-server`: Fixed the server storing the merge of a `lore push --fast-forward-merge` that was
  cancelled while the server merged it. The push answers as cancelled and leaves the branch where
  it was.
