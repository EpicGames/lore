---
type: fix
---

- `lore-revision`: Fixed `lore stage --case keep` and `--case rename` merging two spellings of a
  directory the ignore file or the view excludes, on a case-sensitive file system: the stage
  moved the files below them, and failed where two of them held other content. Entries the stage
  leaves out take no part in the merge; a file the ignore file excludes inside a directory that
  is merged still moves with it. A forced stage takes every entry but Lore's temporary files,
  which no stage takes, and merges them as before.
- `lore-revision`: Fixed `lore stage` staging the deletion of a tracked file beside a directory
  the ignore file excludes under another spelling of its name, on a case-sensitive file system.
  The file is staged as it is, and the directory is left alone.
- `lore-revision`: Fixed `lore stage` merging two spellings of a directory, moving an entry
  whose name is not text, before it rejected the name. The stage and its dry run refuse such a
  name of a file or directory held in a directory both spellings hold before they move anything,
  also in one the ignore file or the view excludes; a symbolic link so named moves with the merge,
  as no stage takes it. A directory only one
  spelling holds moves whole, as does a spelling merged onto an empty directory of the other: the
  stage then rejects the name below it, staging nothing and losing no file, but the directory may
  already be respelled on disk. A dry run moves nothing.
