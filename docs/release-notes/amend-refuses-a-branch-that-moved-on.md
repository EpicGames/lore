---
type: fix
---

- `lore-revision`: Fixed `lore revision amend` replacing the branch's latest revision where it
  was not the revision amended, such as a revision another instance over the same shared store
  had committed on top of it: the revisions after the one amended dropped off the branch. The
  amend now fails with `The branch's latest revision has moved on`
  (`LORE_ERROR_CODE_BRANCH_ADVANCED` from `lore_revision_amend`). After `lore sync`, an amend
  amends the latest revision the sync brought in. With `--force`, the amend replaces the latest
  revision as before, and the revisions after the one amended drop off the branch.
