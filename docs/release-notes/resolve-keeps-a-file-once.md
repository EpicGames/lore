---
type: fix
---

- `lore-revision`: Fixed `lore branch merge resolve`, `lore revision cherry-pick resolve` and
  `lore revision revert resolve` of a conflict over a file one branch moved, or whose directory it
  moved, while the other edited or moved it. Resolving as theirs kept the current branch's file too,
  so the merge committed the file twice, and so did resolving the conflict as the working tree holds
  it after editing the file by hand. Resolving as mine after the merged branch moved the file's
  directory committed the merge without the file, and resolving as theirs there left an out-of-date
  copy in the working tree. Where the current branch moved a file onto a path the merged branch
  edited, resolving that path as theirs committed the merge without the moved file; it now moves the
  file back to the path it left, or, where the current branch put another file there, keeps it at
  the conflicted path with the merged branch's content. Resolving now leaves the file once, with the
  chosen side's content and its spelling of the file's name, or at the conflicted path as the
  working tree holds it. The directories above the file keep the merge's spelling, except a
  directory both branches renamed, which takes the chosen side's spelling. The resolve records a
  change of the file's path as its move, with its edit, so its history goes on; inside a linked
  repository, a resolve of a moved and edited file can still keep it at both paths. A file that
  replaces a directory keeps the chosen side's file ID. It keeps the conflicted path's spelling, not
  the chosen side's, also where the view leaves the path out. A resolve refuses, before it writes
  anything, where it would remove the current branch's file edited since, a spelling of the file
  differing only in case edited since, or a file or a directory edited since where the chosen side
  holds the other (where the view includes the directory, it deletes the entries in it that the view
  leaves out without checking them); where it would write over a file written by hand where the
  merge staged a deletion; where taking the chosen side's spelling of a directory both branches
  renamed would merge the directory's two spellings in the working tree over a file of other content
  or an entry of another kind; and where it writes a file whose spellings differ in case where the
  working tree holds an entry of another kind, at the chosen side's spelling of the file or at a
  directory above it. Where the two paths of such a conflict are resolved to different sides, one
  after the other in either order or as the working tree holds them in one call, the later resolve
  is refused before it writes anything where the staged changes would hold the file at both, also
  where the branches recorded the file under different internal identifiers. Where the branches
  recorded it under one identifier, it is also refused where it would drop the file or undo the
  earlier resolve; under different identifiers, it is refused where the path the move replaced is
  resolved as theirs and the path the file left as mine, in either order, which would drop the moved
  file's content. Resolve both paths to the side the earlier resolve took, or abort the merge: after
  a resolve as theirs that moved the file, a resolve as mine of either path stays refused after an
  unresolve or a restart of a path, which leave the file where that resolve put it. A resolve to one
  side of the path the moved file replaced, after a resolve of that path to the other side moved the
  file away, is refused too, and so is a resolve that would keep one file at two paths, as both
  paths resolved as theirs in one call do where the branches recorded the moved file under different
  internal identifiers. So is a resolve that would keep the file while the merge keeps it at a path
  the view leaves out, and a resolve as the working tree holds it of such a conflict at a path the
  view leaves out, which a resolve to a side settles, and a resolve as mine of the path the file
  left where the view leaves out the path the move replaced, which the merge takes the merged
  branch's file, directory or link at, as the file would be kept nowhere, unless the merge took a
  file there and both paths are resolved as mine in one call; otherwise resolve that path as theirs,
  or abort the merge. Where the current branch's file was moved with `lore stage move` during the
  merge, resolving the conflict as theirs or as the working tree holds it moves that file to the
  conflicted path, and resolving it as mine leaves it where it was moved, so the merge keeps it
  once. A resolve that moves a file's node no longer makes the merge revision record a directory
  both parents hold as added.
- `lore-revision`: Fixed `lore branch merge` of a file both branches moved to one path and edited:
  the merge recorded a move of the file to the path it already held, whether the edits merged
  cleanly, the view left the file out or the conflict was resolved. It records the edit. A merge,
  cherry-pick or revert that adds a file at a path where the current branch holds a file the other
  side holds at another path, resolved as mine, recorded a move of the current branch's file to the
  path it already held, and `lore file history` listed it.
- `lore-revision`: Fixed `lore branch merge resolve`, `lore revision cherry-pick resolve` and
  `lore revision revert resolve` to a side that puts back a directory where the staged changes held
  a file or nothing: the files below it that the view leaves out were dropped from the merge. They
  are now staged with the side's content and internal identifiers in the staged changes alone, and
  nothing is written at their paths.
- `lore-revision`: Fixed `lore branch merge resolve`, `lore revision cherry-pick resolve` and
  `lore revision revert resolve` as mine or theirs of a path the view leaves out, which a resolve of
  every merged path reaches. It wrote the chosen side's file to the working tree there, and where
  the chosen side lacks the file it left the file in the merge. It now stages the chosen side's
  file, with that side's spelling, or the file's deletion, in the staged changes alone and writes
  nothing there, and the file keeps the current branch's file ID where that branch holds a file at
  the path that the chosen side holds nowhere else, as it does in the view. Where the chosen side
  holds a file in place of a directory the working tree holds and the view leaves out, as under a
  rule for that directory alone, a resolve as mine or theirs deleted the directory with everything
  in it; it now leaves it on disk with what it holds. A file one branch moved and edited, resolved
  as theirs there, stays on one node, and a file moved onto a path the other branch edited goes back
  to the path it left on its own node where nothing else stands there, its history going on, as in
  the view.
