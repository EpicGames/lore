---
type: fix
---

- `lore-revision`: Fixed `lore status --scan` over a tracked directory or file the working tree
  holds under its own spelling and another, on a case-sensitive file system: it reported a
  tracked file as deleted and modified, a file that was there as deleted, and a move of the
  directory, differently from run to run, and saved the other spelling as a second node beside
  the tracked one, which later scans and stages read wrongly. The entry spelled as the tracked one
  stands for it, and what the other spelling holds is reported as added at its path on disk. The
  scan saves no second node of one name in a directory: a new file below the other spelling of a
  tracked directory is saved below the tracked directory, so a later `lore stage` stages it as a
  stage that scans does, and a second spelling of a tracked file marks the tracked file dirty.
  Every scan of the working tree that stages nothing reads it so, such as `lore diff` of the
  working tree.
- `lore-revision`: `lore status --scan` saves new entries of one directory that differ only in
  case as one node, and reports each spelling as added. Layouts where the working tree holds
  several spellings of a name and the tree holds the name under none of them are not settled by
  this change.
- `lore-revision`: A tracked file or directory the working tree holds only under another
  spelling, its content unchanged, is marked dirty by `lore status --scan`, with the tracked files
  below such a directory, so a `lore stage` without `--scan` applies the case option to it as a
  stage that scans does, where it staged nothing.
- `lore-revision`: `lore status --scan`, `lore diff` of the working tree and `lore file dirty`,
  given a path in another spelling than the tree's while the working tree holds the tree's
  spelling too, treat the path as that other spelling: what it holds is reported or marked as
  added below the tracked entry, and no tracked file is reported or marked as deleted. `lore file
  dirty` reads the content of such a path, as a scan does.
- `lore-revision`: Where the tracked entry is on disk under its own spelling beside another
  spelling the scan cannot save below it, the scan reports the other spelling as added and a
  `lore stage` without `--scan` does not settle it; `lore stage --scan` applies the case option to
  it. This holds for a second spelling of a tracked file, for a file both spellings of a tracked
  directory hold under one name, and for a file spelled as another spelling of a tracked
  directory.
- `lore-revision`: A `lore status --scan` of a path given in another spelling than the tree's,
  where the working tree holds that spelling alone and its content unchanged, reports and marks
  nothing: with `Dir_Net/A.txt` committed and `DIR_NET/A.txt` alone on disk, a scan of the root
  marks `A.txt` dirty and a scan of `DIR_NET` does not. `lore stage --scan` settles it.
- `lore-revision`: A sync that deletes a directory holding a tracked file beside another spelling
  of its name with other content succeeds, removes the tracked file, and keeps the other spelling
  and the directory around it, as it keeps any untracked file, where it failed with local
  modifications. A reset sync leaves another spelling of a tracked directory as the untracked
  directory it is, where it merged the other spelling into the tracked one and replaced a file
  there holding other content.
- `lore-revision`: A file whose deletion is staged, found again in the working tree under the
  tree's spelling or below another spelling of its directory, is marked dirty by `lore status
  --scan` on the node staged as deleted, where the scan saved a second node of its name beside
  it and a later scan reported the deletion twice. The deletion stays staged until a stage takes
  it back, as `lore stage --scan` does.
