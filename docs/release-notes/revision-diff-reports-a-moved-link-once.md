---
type: fix
---

- `lore-server`: Fixed the thin-client `RevisionDiff` and the legacy `RevisionDiff` and
  `BranchDiff` reporting a link whose pin moved twice to a caller who may not read the linked
  repository, and to any caller when the link also moved its mount or now points at another
  repository. A 3-way diff also reported such a link only to a caller who may not read the linked
  repository. Every diff now reports the link once, the same to every caller, with the repository
  it points at and whether it tracks its parent's branch on each side.
- `lore-server`: A 3-way thin-client `RevisionDiff` reports a link the source moves only to
  another branch as a change where the target leaves the link as it was, and not at all where the
  target moves it alike. Where either side moves only the branch and the other changes the link
  otherwise, it reports one conflict at the mount.
- `lore-revision`: Fixed a 3-way `RevisionDiff`, `BranchDiff` or `lore branch diff` reporting
  nothing where both sides remount a link to different folders of one revision, whether or not
  both also renamed it. The diff reports a conflict, and reports a remount only the source made
  where both renamed the link alike. Merges keep leaving the two mounts to the link's own merge.
- `lore-client`: `lore revision diff` and `lore branch diff` report such a link once, whether or
  not the linked repository can be read, and `lore revision diff` of exactly a link's mount
  reports the link's move.
