---
type: fix
---

- `lore-client`: Fixed `lore revision amend --dry-run` output reading as a real amend. A dry run now prints
  `Previewing amend of the current revision` before it runs, and `Dry-run amend succeeded` instead of `Amend succeeded`
  after the description of the amended revision, as `lore commit --dry-run` does. The output of a real amend is unchanged.
