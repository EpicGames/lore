---
type: fix
---

- `lore-server`: Fixed branch push verification passing a push whose content names a fragment
  list the server cannot load or that is malformed. The server refuses such a push, and one
  whose lists nest deeper than a read follows. A push to a server whose upstream cannot answer
  fails where the server needs the upstream to look up the fragments the content's lists name. A
  push is verified as fast as before, with memory that stays bounded however the content is
  split.
- `lore-client`: Fixed `lore push`, `lore revision restore`, `lore branch merge into`, and the
  metadata uploads of `lore branch metadata set` and `clear` and `lore repository metadata set`
  and `clear`, leaving part of the content unsent where the local store failed while the command
  collected what to upload, or held a part of the content that does not load or that a read
  refuses, or, for a `lore push` that resends what the remote reported missing, where the
  remote could not answer whether a part of the content is a fragment list. The command fails
  instead.
