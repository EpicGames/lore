---
type: fix
---

- `lore-server`: Fixed a server image built from `lore-server/Dockerfile` carrying on after a
  panic in one of its tasks, and running with debug assertions. The image is built with the
  `release-lto` profile, as the server of a published release is, so building it takes longer and
  more memory.
