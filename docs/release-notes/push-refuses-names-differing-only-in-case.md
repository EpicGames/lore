---
type: breaking
---

- `lore-server`: A push fails with an invalid-argument error, and the branch's latest does not
  move, where the revision holds two entries in one directory whose names differ only in case,
  in a directory the push adds or changes, or in the root. Lore matches names case-insensitively,
  and a Lore client never commits such a pair, but a client built from other code could push one.
  A directory below the root that the push leaves as it is is not checked, so a revision stored
  before this check stays readable. A push that leaves such a directory as its parent holds it
  succeeds; a merge is compared with each of its parents, and is refused where the directory
  differs from either. A push that changes a directory already holding such a pair is refused
  until a revision removes or renames one of the two entries.
- `lore-revision`: A push from the client, `lore revision restore` and `lore branch merge into`
  fail the same way, before they upload the revision, where it holds such a pair in a directory
  it adds or changes against the revision it is committed on, or in the root.
