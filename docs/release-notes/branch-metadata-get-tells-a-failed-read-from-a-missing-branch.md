---
type: fix
---

- `lore-server`: Fixed `BranchMetadataGet` answering `NOT_FOUND` when the server failed to read
  the metadata pointer of a branch that exists. A branch with no metadata pointer still answers
  `NOT_FOUND`; any other failed read now answers `INTERNAL`, or `RESOURCE_EXHAUSTED` where the
  store sheds it, so a lock command or `lore_revision_graph_branch_metadata_get` reports the
  failure rather than a missing branch.
