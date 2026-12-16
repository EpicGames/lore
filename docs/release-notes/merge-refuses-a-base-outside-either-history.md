---
type: fix
---

- `lore-revision`: Fixed `lore branch merge`, `lore sync` of a diverged branch, `lore branch diff`
  and `lore file diff --diff3` using a base revision that only one side's history holds. The side
  whose history lacks that base then appeared to have undone the changes leading up to it, so a
  merge could revert them without reporting a conflict. These commands now fail with "Branch
  history is divergent" where they find no base that both histories hold, and use the same base as
  before where they find one. You can meet the refusal when you merge or diff a branch and the
  branch it was created from, after the latter was rewritten from a revision below the branch
  point, where that revision is more than about 500 revisions below the branch point or below the
  rewritten branch's latest revision. `lore revision cherry-pick` can still apply the branch's
  revisions. On a link that holds uncommitted work, such as a staged change or a pending merge,
  `lore branch merge start --link` can still use a base that only one side's history holds, as
  before. Once that merge is committed, `lore branch merge`, `lore sync`, `lore branch diff` and
  `lore file diff --diff3` can fail with "Branch history is divergent" for a branch whose history
  holds that merge, although both histories hold the base.
- `lore-server`: Fixed `BranchDiff` and the thin client's `RevisionDiff` answering a diff against
  a base revision that only one side's history holds. Where no base both histories hold is found,
  `BranchDiff` answers `INVALID_ARGUMENT` and `RevisionDiff` answers `FAILED_PRECONDITION`.
