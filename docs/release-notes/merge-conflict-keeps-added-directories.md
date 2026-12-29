---
type: fix
---

- `lore-revision`: Fixed `lore revision info --delta` and a directory's history showing a
  directory as modified where a merge, cherry-pick or revert brought it in, such as one the other
  branch moved to a new path or renamed only in case, and left a conflict below it that was
  resolved before the commit. Without the conflict, the directory already showed as added or
  moved. `lore revision restore`, run on a revision that holds a directory the branch's latest
  revision lacks, also records that directory as added rather than modified.
- `lore-revision`: Fixed `lore revision info --delta` and a directory's history showing a
  directory as added, with the modify flag set, where the branch already held it and a merge,
  cherry-pick or revert left a conflict at a file below it that was then resolved taking their
  side and committed. Resolving a file, taking either side or marking it resolved, also no longer
  sets the modify flag on the directories above it that it keeps, but for a forced resolve, which
  still sets it on such a directory that carries no conflict of its own, and `lore status` no
  longer shows them as conflicts resolved to the side a resolve took. Where both branches renamed
  such a directory only in case, to different spellings, resolving a file in it taking their side
  records the directory as moved to their spelling (`V Dir/sub -> Dir/SUB (M)`) rather than as
  modified, and a resolve that moves the current branch's copy of a file into a directory with a
  conflict of its own no longer records that directory as modified either.
- `lore-revision`: Fixed `lore revision info --delta` and a directory's history showing a
  directory as added where both branches had added it, or moved it to the same path, so the
  branch already held it there. A merge, cherry-pick or revert recorded it so, with or without a
  conflict below it, and so did a fast-forward merge on push (`lore push --fast-forward-merge`).
  It now shows as modified by the merge (`M <path> (M)`, action `keep` in `--json`), as does a
  directory the merge changes below.
- `lore-revision`: Fixed `lore commit` refusing a merge, cherry-pick or revert after every file
  below a conflicted directory was marked resolved. A directory carries a conflict of its own
  where, for example, this branch deleted it and the other renamed it only in case while editing
  the files in it. Marking those files resolved left the directory in conflict, and resolving them
  taking a side marked it resolved with the first file, while other conflicts below it were still
  open. A resolve now marks such a directory resolved once nothing below it is in conflict,
  conflicts at link mounts included, in the repository and in a linked repository, and reports it
  with the event that reports a resolved file (`lore branch merge resolve` lists it among the
  resolved conflicts). Resolving a file merged without a conflict, taking a side, leaves the
  directory above it in conflict, as marking the file resolved does. Inside a linked repository, a
  resolve that names such a directory, or a directory above it, with nothing in conflict below it,
  resolves it where it was refused: taking a side that lacks the directory deletes it, unless that
  loses local work in it (an entry the merge does not track, a file changed since, or one the
  resolve cannot read), whether or not the instance's view leaves that out; where the view leaves
  out a tracked file in it, the resolve removes the directory from the working tree but leaves it
  staged, and in conflict. Taking a side that holds a directory there, or marking it resolved,
  keeps what the merge staged in it; `lore status` shows the directory resolved to the side taken,
  as in the repository. Such a resolve also takes a side of a directory an earlier resolve marked
  resolved or kept. In the repository, marking a file below it unresolved again reopens the
  directory and reports it as unresolved.
- `lore-revision`: Fixed a resolve deleting files that the merge does not track, or that changed
  since, where the instance's view leaves them out and the resolve removes the folder holding
  them, to put a file in its place or to settle a conflict at a link mount. The resolve is now
  refused, as it is for such files in the view, and also where the folder holds a repository
  created inside it, a symbolic link, or an entry the resolve cannot read, which removing the
  folder would delete, where the folder is a symbolic link, which removing it would delete, and
  where a folder above it is one, which the removal would follow out of the working tree.
