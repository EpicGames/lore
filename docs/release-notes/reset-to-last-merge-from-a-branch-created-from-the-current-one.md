---
type: fix
---

- `lore-revision`: Fixed `lore reset --last-merged-from <branch>` and
  `lore_file_reset_to_last_merged` failing with `BranchNotFound` (87) for a branch created from the
  current one, such as a feature branch named on `main`. The reset
  restores the files as the last merge from that branch holds them, or, where no merge from it is
  found, as the branch point between the two branches holds them. A reset on a revision older than
  the branch point fails with `InvalidArguments` (3), whichever branch was created from the other.
  For a branch the current one was created from, it restored the files as that branch point, a
  revision the instance's history doesn't hold.
