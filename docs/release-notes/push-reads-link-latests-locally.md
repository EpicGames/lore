---
type: improvement
---

- `lore-revision`: `lore push` from a repository with links reads the latest revision of each
  link's branch from the local store, rather than querying the remote for every link whose branch
  latest isn't stored locally. A push from a parent with many links no longer makes one remote call
  per such link in series, nor a token exchange to read the branch latest of a linked repository
  the caller isn't granted. A link whose latest revision was pushed or synchronized already is
  no longer pushed again by every later push.
