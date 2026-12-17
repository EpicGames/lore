---
type: fix
---

- `lore-revision`: Fixed a renamed file on an SWFS instance taking the content of a new file committed at its old
  path when the Lore service had restarted between the rename and the commit, and a command that read such a file
  failing.
- `lore-revision`: A renamed file on an SWFS instance, and a file below a moved directory, keeps its content when
  a sync changes or removes the file at its old path.
- `lore-revision`: A command on an SWFS instance that holds renamed files starts sooner: it no longer copies
  their content first.
- `lore-revision`: Fixed a file that a sync changed on an SWFS instance showing its earlier content when a program
  read it at the moment the sync finished.
