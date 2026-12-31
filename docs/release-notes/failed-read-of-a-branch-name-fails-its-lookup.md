---
type: fix
---

- `lore-revision`, `lore`: Fixed `lore branch archive` reporting that a live branch doesn't exist,
  and `lore_revision_graph_branch_archive` reporting it as archived, when the local store failed to
  read the mapping of the branch's name. They now fail with that read's error, and the branch
  stays live in the local store. A command that takes a branch by name, such as `lore branch info`,
  `lore branch switch`, `lore branch reset`, `lore branch metadata set` or
  `lore file history --branch`, fails with the read's error too, where it went on to ask the
  remote or reported that the branch doesn't exist.
- `lore-revision`, `lore`: Fixed `lore branch reset`, `lore reset --last-merged-from`,
  `lore file history --branch`, the branch metadata commands and `lore branch create --force`
  reporting a branch that doesn't exist, or for the create one that already does, when the remote
  failed while they looked a branch up. They now report an internal error where a query failed, and
  the connection's error where the connection to the remote's revision service did. A remote that
  can't be reached at all still reads as a branch that doesn't exist.
- `lore-revision`: Fixed `lore branch create` with the ID of a live branch and another name
  renaming that branch, with both names then mapping to it, when the store failed to read the
  mapping of the branch's own name. `lore branch create`, `lore link add` and a merge that adds
  links also fail, where they took a name in a linked repository as free when they couldn't read
  its mapping.
- `lore-server`: Fixed `BranchDelete` answering that it deleted a live branch when the store failed
  to read the mapping of the branch's name, and `BranchCreate` renaming a live branch as above.
  They now neither archive nor rename the branch, and answer `RESOURCE_EXHAUSTED` where the store
  sheds the read, which a client retries. For any other failure `BranchCreate` answers `INTERNAL`,
  and `BranchDelete` `INTERNAL`, or `UNAVAILABLE` where the check for the branch's locks on a server
  with the causal lock service can't read the mapping.
