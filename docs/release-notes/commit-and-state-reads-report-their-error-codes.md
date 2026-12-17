---
type: breaking
---

- `lore-capi`: `lore_revision_tree_commit` and `lore_revision_tree_commit_async` report what
  stopped the commit. A `branch` key naming a branch that doesn't exist, on a handle loaded from
  a revision, reports `LORE_ERROR_CODE_BRANCH_NOT_FOUND`, where it reported
  `LORE_ERROR_CODE_INVALID_ARGUMENTS`. A remote that refuses the caller or
  can't serve the call reports `LORE_ERROR_CODE_NOT_AUTHENTICATED`,
  `LORE_ERROR_CODE_NOT_AUTHORIZED`, `LORE_ERROR_CODE_SLOW_DOWN`, `LORE_ERROR_CODE_DISCONNECTED`,
  `LORE_ERROR_CODE_NOT_CONNECTED` or `LORE_ERROR_CODE_MAINTENANCE`, where it reported
  `LORE_ERROR_CODE_INVALID_ARGUMENTS` or `LORE_ERROR_CODE_INTERNAL`. A store failure while the
  call looks up the branch reports `LORE_ERROR_CODE_INTERNAL`, where it reported
  `LORE_ERROR_CODE_INVALID_ARGUMENTS`. A read of the branch's latest revision that is refused
  or that fails stops the commit with that read's code, and nothing is written, where the
  commit went on as if the branch had no latest revision. `LORE_ERROR_CODE_INVALID_ARGUMENTS`
  is left to arguments the caller can fix. A caller that reads it as a missing branch should
  check for `LORE_ERROR_CODE_BRANCH_NOT_FOUND`, and one that retries on it should retry on the
  remote's codes.
- `lore-revision`: A read of a revision's state that is cancelled, or that finds the remote
  disconnected, not connected or in maintenance, is reported as `Cancelled` (33),
  `Disconnected` (28), `NotConnected` (29) or `Maintenance` (30), where it was an internal error
  (-1, exit status 255), wherever the command or call reports that code.
