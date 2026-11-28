---
type: fix
---

- `lore-revision`: Fixed `lore stage --case keep` replacing a file with a symbolic link, or one
  dangling symbolic link with another, when it merges two spellings of a directory on a
  case-sensitive file system. The merge follows no symbolic link: a symbolic link against a file
  or a directory, and two symbolic links with different target text, fail the stage and change
  nothing; two symbolic links with the same target text are merged. The merge a sync or a reset
  makes follows no symbolic link either. On Windows this holds for symbolic links to files and
  directories and for junctions, which the merge followed as the file or directory they lead to.
- `lore-revision`: Fixed `lore stage --case rename` of a path through a symbolic link spelled as
  another case of a tracked directory renaming the directory to the link's spelling. The stage
  now fails and leaves the tree and the working tree as they are.
