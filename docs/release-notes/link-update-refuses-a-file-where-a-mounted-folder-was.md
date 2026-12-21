---
type: fix
---

- `lore-revision`: Fixed `lore link update` moving a link that exposes a folder to a revision that
  holds a file at that folder's path, which left the link exposing the file. The update is now
  refused, as it is where the revision holds nothing at that path, and every link of the
  repository keeps its pin. A commit that moves the other links of a repository mounted at several
  paths, and a merge that moves a link, refuse such a revision too.
