---
type: fix
---

- `lore-revision`: Fixed `lore stage --case keep` failing with a "No such file or directory"
  rename, after it had changed the working tree, when the targets spell one tracked directory in
  two cases and a target the working tree does not hold lies below another tracked directory held
  only under another spelling. The stage now takes the tree's spelling for both directories and
  stages the absent target as deleted. With `--case rename`, the same layout no longer renames the
  second directory back to the tree's spelling when the working tree also holds that spelling.
