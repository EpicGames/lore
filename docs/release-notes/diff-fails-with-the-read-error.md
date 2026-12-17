---
type: fix
---

- `lore-client`: Fixed `lore revision diff` and `lore file diff` failing with an internal error where a revision's
  tree could not be read, such as offline where the instance does not hold it. They now fail with the read's error.
- `lore-client`: Fixed a diff limited to paths, and the stage of a path during a merge, taking a path whose lookup
  failed, such as offline, for one the revision does not hold. They now fail with the lookup's error.
- `lore-capi`: The same for `lore_revision_diff`, `lore_file_diff` and the calls that diff or stage limited to paths.
