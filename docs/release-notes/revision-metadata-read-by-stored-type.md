---
type: fix
---

- `lore-revision`: Fixed reserved revision metadata being read by the length of its value rather
  than by the type it was stored under, so a value set by hand with `lore revision metadata set`
  could read as a timestamp, or as the origin of a cherry-pick or revert. A value stored under
  another type now reads as absent.
- `lore-revision`: Fixed `lore revision cherry-pick restart`, `lore revision revert restart` and
  their `resolve theirs` reporting success without doing anything when the cherry-pick or revert in
  progress has no valid origin revision. They now fail with an error that names the missing origin.
