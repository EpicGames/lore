---
type: breaking
---

- `lore-revision`: `lore branch merge start` carries the changes of a folder the other branch
  replaced with an auto-following link into the linked repository also where the repository is
  linked more than once, and inside every linked repository the merge merges, where it used to
  leave a conflict at the mount. The folders replaced with links to one repository land in one new
  revision of it, and the merge pins every link to the repository there. Update a script that
  expects these folders in conflict at the mount to expect their changes merged. A folder still
  left in conflict at its mount one link deep resolves at its mount. A merge that would leave such
  a folder in conflict deeper than that, or outside every part of a linked repository the working
  tree shows, is refused before anything is staged: merge the branches of that linked repository
  in an instance of it first, then merge again.
- `lore-revision`: A merge of a folder changed on one branch and replaced on the other with a
  link to a repository the caller can't read is refused before anything is staged, naming neither
  the folder nor the repository, where it used to leave a conflict at the mount. This holds
  whether or not the link follows its parent's branches. A caller needs read access to the linked
  repository to merge such a branch.
