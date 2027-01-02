---
type: fix
---

- `lore-revision`: Fixed the file dependencies that merging leaves. `lore branch merge`,
  `lore branch merge into`, a sync that merges divergent history, `lore revision cherry-pick`,
  `lore revision revert` and `lore revision restore` could point a dependency of the files they
  bring in at unrelated files, record it in the list of only one of its two files, and drop the
  dependencies the current branch had added. `lore clone --root-file` and `lore sync --root-file`
  then left out files that were needed. For each file the merged branch changed, the dependencies
  either branch added now stay and those either removed go, tags the same way, in the lists of both
  files. They never cause a conflict. A merge in which both branches changed one file in different
  ways, with or without a conflict, still treats dependencies as before, and so does one that moves
  a file or a folder or puts one in place of another. Deleting one folder and adding another counts
  as a move. In a linked repository, a merge that joins the texts of such a file merges its
  dependencies. A dependency of a file the merged branch changed is dropped where the result doesn't
  hold its other file. Merging offline, or while the remote can't be reached, fails before it
  changes any file where the local store lacks the custom metadata of a file whose dependencies it
  merges, and names that file: merge once online. Where the remote lacks the metadata too, merging
  warns, names the file, and takes it as having no dependency. Dependencies that an earlier release
  pointed at the wrong files can't be told from right ones, so they stay as they are: list them with
  `lore file dependency list`, and remove and add them again where they're wrong. A dependency on a
  folder or a link can still name another one where the branches added, moved, renamed or replaced
  folders or links. Merging still doesn't bring a dependency committed without a change to the
  content of either of its files, and merging back a branch that changed one of them then removes
  it: change one of the files in the same revision to have the dependency merged.
