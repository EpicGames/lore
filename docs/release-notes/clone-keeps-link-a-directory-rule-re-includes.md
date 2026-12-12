---
type: fix
---

- `lore-revision`: Fixed `lore clone --view`, `lore sync` and `lore reset` leaving out a link that
  a rule for any path excludes and a rule ending in `/` re-includes, such as `Lib` under `/*` and
  `!/Lib/`, or that holds a file a rule re-includes. The instance held nothing at the mount, a
  sync didn't add, repin or remove the link, and `lore link add` and `lore layer add` left out
  such a link nested in the tree they add. A clone, sync or reset now reads such a link's
  repository, as it reads one the view keeps.
- `lore-revision`: Fixed `lore clone` and `lore sync` leaving a link's mount empty on disk where
  the mount holds nothing the view keeps. Clone, sync and reset create such a mount only where a
  rule names it or the linked tree is empty, as they create a directory. With no view, a mount
  whose linked tree holds only links you can't read is no longer created.
- `lore-revision`: Fixed a sync of a link's removal leaving a file below the mount, where the view
  excludes the directory holding the file and re-includes the file.
