---
type: feature
---

- `lore-revision`: Revisions can track symbolic links whose targets stay inside the repository. A link is a file node with a new mode flag whose content is the relative target text; the state and node block formats do not change, so an older client reads a link node as a small text file. Target text is validated lexically when staging, committing, pushing and writing, and resolved against the revision's tree, never by following the disk. Valid text that names no node is a broken link and commits.
