---
type: fix
---

- `lore-server`: Fixed a push accepting a revision that introduces a node name the client's
  rules refuse when it stores a name, such as a name that is not valid UTF-8, `.`, `..`, a name
  holding `/`, `\` or a NUL, the repository's own directory, an empty name or a name over the
  length bound, and it became the branch's latest. The push fails as a whole with an
  invalid-argument error naming the entry, and the branch's latest does not move.
  A name the revision's first parent already holds in the same node is not checked again, so a
  name stored before this check never blocks a push.
- `lore-revision`: Fixed a node being stored under an empty name, or under a name holding a NUL
  after its first byte; every writer of a node name refuses both.
- `lore-revision`: Fixed syncing, cloning or listing a revision failing with an internal error on
  a node whose stored name is not valid UTF-8. Such a node, and one whose stored name holds a NUL,
  is skipped with a warning, as a node under any name the rules refuse is.
- `lore-revision`: Fixed a sync writing what a directory with an empty stored name holds into the
  directory above it, and failing on a file with an empty stored name, and a clone failing on
  either. Such a node, which only the root may be, is skipped with everything below it, with a
  warning, as a node under any name the rules refuse is.
