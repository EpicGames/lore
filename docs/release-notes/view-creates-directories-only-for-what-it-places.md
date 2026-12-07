---
type: improvement
---

- `lore-revision`: Under a view, `lore clone`, `lore sync`, `lore branch switch`, `lore sync --view`,
  `lore reset`, `lore branch merge`, `lore revision cherry-pick`, `lore revision revert`,
  `lore layer add` and `lore link add` create a directory the view keeps for itself only where a
  rule of the view names it, or where the revision holds it empty. A rule names a directory where
  it is a re-inclusion ending in `/`, such as `!/Engine/Content/` or `!/Plugins/*/`, or a path
  without wildcards, such as `!/Engine/Content`: under `/*`, `!/Engine/Content/` and
  `/Engine/Content/*`, the instance holds `Engine/Content` empty. Any other directory is created
  only for a file, link or layer placed in it. A view leaving out files by pattern, such as
  `/Plugins/**/*.uasset`, no longer leaves an empty directory for each folder those files sit in:
  on a large production view of 1.1 million files this removed 3.2 of 3.94 million directories,
  cutting a copy-on-write instance clone from 248 to 116 seconds, the first `lore status --scan`
  from 107 to 39 seconds, and an instance delete from about 390 to about 150 seconds. The working
  tree also no longer shows the names of those folders, which a view leaving out everything in
  them gives no reason to show. A merge, cherry-pick or revert that deletes the last entry of a
  directory the view keeps, where the view leaves that entry out, creates the directory the
  revision then holds empty. To keep a folder whatever the view leaves out of it, write a rule
  naming it, such as `!/Plugins/Shared/`. A sync, branch switch or `lore sync --view` that removes the last file the view
  keeps in a directory removes the directory, unless the view names it, the revision holds it
  empty, or it holds an untracked or ignored file; a merge, cherry-pick, revert,
  `lore sync --reset`, a sync with `--root-file` and a change of a link's pin leave it. An instance
  created before this change keeps the empty directories it holds, which `lore status` doesn't
  list.
