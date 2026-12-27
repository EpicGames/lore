---
type: fix
---

- `lore-server`: Fixed the disk space check of the local stores holding one of the server's request
  workers for as long as a volume that stops answering keeps it waiting. The check runs on a thread
  of its own, `lore-disk-space`, so such a volume stalls only that thread.
