---
type: fix
---

- `lore-revision`: Fixed a failed `lore commit` through links leaving a linked repository's branch
  at a revision no revision of the parent pins, or with its divergent status cleared. Where reading
  a branch's latest revision failed as well, a commit that failed before it moved its own branch
  left the linked branches it had moved, and `lore commit --link` that failed after it moved the
  link's branch left that branch moved. Both now move those branches back. A commit that can't
  read a linked branch's divergent status now stops with that error before the branch moves, where
  it went on as if the branch were convergent, so a failure later in the commit moved the branch
  back as convergent and a sync or push then took it as on the remote's history.
