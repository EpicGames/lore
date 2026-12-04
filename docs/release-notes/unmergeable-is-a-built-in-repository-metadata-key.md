---
type: breaking
---

- `lore-revision`: the repository metadata key `unmergeable` is built in. `lore repository metadata clear` without a
  key clears every other key and keeps `unmergeable`, so a caller with write access alone can run it while the key is
  set. A clear that names the key fails with `InvalidArguments` (3). To leave no extension unmergeable, set the key to
  an empty value, which takes the same access as any other change of the key.
