---
type: improvement
---

- `lore`: `lore_revision_graph_revision_resolve` keeps the revision state and metadata it reads at
  the remote in the local store. Resolving a branch's latest again asks the remote only which
  revision is the latest, and resolving a revision number again asks it only for the revisions it
  lists with that number: the latest revision's state and the metadata are read from the local
  store. A hash is still looked up at the remote on every call.
  With no location flag, the local store, consulted after the remote, then also reports a revision
  a hash names that only the remote held before the call, and so does a later resolve in the local
  store.
