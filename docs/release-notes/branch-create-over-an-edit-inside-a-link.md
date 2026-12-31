---
type: fix
---

- `lore-revision`: Fixed `lore branch create` with an uncommitted edit inside a link, staged or
  only marked dirty, making a branch in the linked repository that the server couldn't read. On
  such a branch, `lore lock acquire` through the link failed as disconnected, switching to the
  branch in the linked repository failed, and so did pushing the next commit. Where the repository
  was linked at another path too, the create was refused as diverged. The linked branch now starts
  at the revision the edit was made on, or at the newest one where links pin several, and the edit
  stays uncommitted. Where the edit is below an older pin and the create moves links below the
  newest one onto the branch, it's still refused, and says how to pin the links. A merge pending
  inside a link stays pending on the new branch.
- `lore-revision`: Fixed `lore branch create` making the same kind of branch over a link pinned to a
  revision that isn't uploaded yet, or that builds on one: a merge, a commit made offline, or what an
  earlier branch create wrote to repin a nested link. The create now fails with `invalid arguments`
  (exit code 3) and names the branch to push first. It doesn't notice an unpushed revision below the
  pinned one that was made in an instance with another store. With `--force`, a create refused for
  this leaves the branch it was to replace as it is, unless the link is in a layer.
- `lore-revision`: Fixed `lore branch create` over a link removed, but not committed, from inside
  another link. Where that other link was itself just added, updated or merged, the repository didn't
  get the branch. Where a link kept elsewhere pinned the repository at an older revision, the branch
  started there, and a commit through the removed link, once put back, couldn't be pushed. The
  repository now gets the branch at the newest revision its links pin, the removed one included.
  Where those revisions diverged, the create is refused until the removal is committed or the links
  are pinned on one line.
