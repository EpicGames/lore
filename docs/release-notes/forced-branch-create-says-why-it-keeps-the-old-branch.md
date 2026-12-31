---
type: breaking
---

- `lore-revision`, `lore`: `lore branch create --force` and a forced `lore_branch_create` say why
  they couldn't replace a branch. Where the archive of the branch that has the name failed and the
  name was still taken, they answered that the branch already exists (57). They now fail with the
  archive's reason and its code: a protected branch (47), the current branch (48), the default
  branch (49), or the code the remote or the local store failed with, such as 17 for a remote that
  refuses the archive and 28 for one lost during it. A script or program that tests a forced create
  for 57 has to test for any failure instead. A forced create can still answer 57, as where `--id`
  names a live branch of another name, or where no archive failed and another branch took the name
  meanwhile. A create without `--force` answers as before.
