---
type: fix
---

- `lore-revision`: Fixed `lore revision find` and `lore_revision_find` reporting an internal error
  where the remote refuses the caller. They fail with the refusal, not authenticated or not
  authorized. A find by number fails as soon as the remote refuses to list the revision, and asks
  the remote nothing more.
