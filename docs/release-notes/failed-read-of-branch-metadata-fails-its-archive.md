---
type: fix
---

- `lore-revision`, `lore`: Fixed `lore branch archive` reporting that a live branch doesn't exist when
  the local store failed to read the branch's metadata and the remote didn't supply it. It fails with
  the read's error, and so does `lore_revision_graph_branch_archive`.
- `lore-server`: Fixed `BranchDelete`, through `urc.rpc` and `lore.revision.v1` alike, answering that
  it deleted a live branch when the archive failed to read the branch's metadata. It answers
  `RESOURCE_EXHAUSTED` where the store sheds the read and `INTERNAL` otherwise, or, through `urc.rpc`
  on a server with the causal lock service, `UNAVAILABLE` where the check for the branch's locks
  can't read the metadata.
