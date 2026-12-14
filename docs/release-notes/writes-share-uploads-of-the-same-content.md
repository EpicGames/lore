---
type: improvement
---

- `lore-storage`: Concurrent writes of the same content under several contexts in one repository
  share an upload to the remote. This happens, for example, when committing duplicated files. The
  writes wait for the upload already in flight, then copy the association it leaves rather than
  each sending the payload. A write that reaches the remote just after that upload ends can still
  send it again. If the shared upload fails, each write sends the content itself. If the remote
  keeps throttling the shared upload until its retries run out, the content stays local and isn't
  durable. In that case, writes don't send it again for each context. `lore push` still uploads
  each address it finds missing on the remote.
