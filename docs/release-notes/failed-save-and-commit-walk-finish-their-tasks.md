---
type: fix
---

- `lore-revision`: Fixed `lore commit` and other commands that save the revision state returning
  on a failure before the work they had started finished, including the commit's walk of removed
  directories. They now finish that work before they report the first error.
