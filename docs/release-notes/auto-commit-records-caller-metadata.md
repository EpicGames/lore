---
type: feature
---

- `lore`: `lore_revision_sync` and `lore_branch_merge_start` take `metadata_keys`,
  `metadata_values` and `metadata_formats`, one value and one format per key. The merge revision
  a diverged sync or a conflict-free merge commits records these keys, so a caller that connects
  as an account id can name the author in `created-by`. Keys the commit sets itself, such as
  `committed-by`, are refused. Unlike `--inherit-metadata`, which carries keys over from the
  source revision, these are the caller's own values.
