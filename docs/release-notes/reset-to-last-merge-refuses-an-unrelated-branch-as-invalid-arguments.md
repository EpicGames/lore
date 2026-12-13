---
type: breaking
---

- `lore-revision`: `lore reset --last-merged-from <branch>` and `lore_file_reset_to_last_merged`
  report the current branch, or a branch neither created from the current one nor one the current
  branch was created from, as `InvalidArguments` (3), where they reported `BranchNotFound` (87).
  Scripts and C API callers that test these cases for 87 should test for 3.
