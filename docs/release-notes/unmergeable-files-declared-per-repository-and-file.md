---
type: feature
---

- `lore-revision`: A repository can declare which files are unmergeable, in the repository metadata
  key `unmergeable`, a comma-separated list of extensions such as `uasset,umap,psd`, matched against
  a file's name without regard to case. A file can carry a decision of its own, unmergeable or
  mergeable, which wins over the list, or leave it to the list, which is auto; no command sets one
  yet, and nothing acts on either declaration yet. A file's decision is part of the revision:
  changing it alone is a modify of the file, and it survives an edit, a move and a merge. A merge of
  two branches giving one file different decisions takes the stronger, unmergeable over mergeable
  over auto, with no conflict. A client built before this release drops a file's decision when it
  modifies the file, so until every client is on this release the extension list is the dependable
  declaration.
