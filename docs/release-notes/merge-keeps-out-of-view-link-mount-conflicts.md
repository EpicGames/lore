---
type: fix
---

- `lore-revision`: Fixed `lore branch merge start` in a sparse view silently taking the merged
  branch's side at a link mount the view excludes, where one branch holds a link and the other a
  folder, a file or nothing: the merge deleted the link and staged the other branch's folder in
  its place, or replaced a folder with the link. The conflict now stays open whatever the view. It
  is listed by the merge, `lore branch merge conflicts list` and `lore status`, nothing is written
  below the mount, and `lore commit` is refused until `lore branch merge resolve` settles it.
  Resolving a mount conflict to either side warns that the other side's change there is not
  taken. A merge started by an earlier release that took the merged branch's side at such a mount
  must be aborted and merged again. A user the linked repository refuses is refused the merge at
  any such conflict, inside nested links too, with `Not authorized` before anything is staged,
  without naming the link; a fixed link used to conflict at the mount.
- `lore-revision`: Fixed `lore branch merge start` going through for a user the linked repository
  refuses, where both branches added a fixed link to it at one path at different pins.
