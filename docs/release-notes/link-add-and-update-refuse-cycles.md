---
type: fix
---

- `lore-revision`: Fixed `lore link add` and `lore link update` accepting a link that closes a
  cycle: a link to a repository the mount is already inside, or to a revision that links back to
  one through its own links. Both now fail with an invalid-arguments error naming the mount and
  the repositories of the loop, and leave the links, the working tree and the linked repository's
  branches unchanged. A linked repository the user can't read is skipped. `lore link update` of a
  link that already closes a cycle refuses a new pin that still closes it. Linking a repository
  into itself now exits with the invalid-arguments code 3 rather than an internal error.
