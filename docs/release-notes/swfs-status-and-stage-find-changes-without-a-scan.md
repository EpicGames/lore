---
type: improvement
---

- `lore-revision`: `lore status` on an SWFS instance lists the files you changed with no `--scan`,
  and `lore stage` of a directory takes them with no `--scan` and no earlier status, as on a FUSE
  instance. Both compare only the paths SWFS holds changed, so they don't walk the tree, and a
  status or stage of one directory reads nothing where nothing at, below or above it changed. A
  script that ran `lore status` on an SWFS instance to read back what an earlier scan had marked
  now gets the working tree's changes as they stand.
- `lore-revision`: `lore stage --scan` on an SWFS or a FUSE instance finds its changes as
  `lore stage` does there, from what the instance holds changed, and no longer walks each
  directory it names. `--scan` adds nothing on such an instance. `lore --force stage` still walks
  them.
- `lore-revision`: an SWFS instance no longer decides that a file is unchanged from the modified
  time Lore recorded for it. A file SWFS holds unchanged is compared by the address the revision
  holds for it, which reads nothing, and a file you wrote is compared by its content.
