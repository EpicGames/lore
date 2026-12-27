---
type: fix
---

- `lore-server`: Fixed a server whose disk space check could hang, keep its low-space warning from
  appearing and keep the server from shutting down, when a volume mounted on the host that holds
  no local store stopped responding, such as a dead network mount. The check no longer reads other
  volumes: it reads free space only at the paths of the server's local stores, so a store under a
  directory quota gets its own reading. The low-space warning's `mount_point` field is replaced by
  a `volume` field, which on Linux holds a store path, or its nearest existing parent directory,
  rather than the mount point: update any log query or alert that reads `mount_point`.
- `lore`: Fixed reading the volume and free space on Windows of a directory whose path is 260
  characters or longer, which could fail cloning an instance into such a directory, and of a
  network share's root named without a trailing backslash, such as `\\server\share`.
