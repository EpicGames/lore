---
type: feature
---

- `lore`: Added `lore_revision_graph_revision_find_key` and
  `lore_revision_graph_revision_find_value`, with `_async` variants, which find the newest revision
  on a line whose metadata holds a key, or holds it with a typed value. A find walks back through
  first parents from a revision identifier at one location: the local store under the `local` or
  `offline` flag or on a storage handle without a remote, and the remote otherwise. It reads at
  most the depth it is given, and fails with error code 88 where no revision matches.
