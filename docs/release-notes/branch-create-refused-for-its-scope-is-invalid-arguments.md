---
type: fix
---

- `lore-transport`: Fixed a push that creates or restores a branch the server refuses for its
  scope, a purged scope, one a purge has marked, or a scope that isn't live, failing as an internal
  error (exit code 255). It fails with invalid arguments (exit code 3), carrying the server's
  message, which names the scope. A branch-create hook's refusal with `FAILED_PRECONDITION` fails
  the same way, with the hook's message. A refusal that names a fragment the server lacks keeps its
  own error.
- `lore`: Fixed `lore_revision_graph_branch_create` failing with `LORE_ERROR_CODE_INTERNAL` where
  the remote refuses the create with `FAILED_PRECONDITION`, as for the restore of a branch whose
  scope a purge removed or has marked. It fails with `LORE_ERROR_CODE_INVALID_ARGUMENTS`, carrying
  the remote's message, except a refusal naming a blob the remote lacks, which fails with
  `LORE_ERROR_CODE_ADDRESS_NOT_FOUND`.
