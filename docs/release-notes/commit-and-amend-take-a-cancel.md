---
type: feature
---

- `lore-capi`: `lore_revision_commit` and `lore_revision_amend`, and their `_async` forms, stop
  part way when their cancel token is cancelled while they run in the calling process on an
  ordinary instance, and complete with `LORE_ERROR_CODE_CANCELLED`. A commit stops only before it
  records that it publishes its revision: the current revision, the staged changes and the
  branch's latest stay as they were, and the stores can keep content that nothing refers to. A
  linked repository's branch the commit already moved is moved back to the latest it replaced.
  Once a commit records that it publishes its revision it runs to its end, the commit of each
  staged layer included, and reports its own status. On a virtual instance neither call stops part
  way.
