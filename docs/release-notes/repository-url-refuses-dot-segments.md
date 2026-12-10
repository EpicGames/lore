---
type: fix
---

- `lore-revision`: Fixed `lore repository create`, `info`, `delete`, `rename`, `lore clone` and
  `lore link add` resolving a `.` or `..` segment in a repository URL's path, which created,
  opened, cloned, linked, deleted or renamed another repository: `lores://host/org/../other`
  named `other`. A repository URL whose path has a `.` or `..` segment, plain or percent-encoded
  such as `%2e%2e`, is now refused with an invalid arguments error that names the segment.
