---
type: fix
---

- `lore-server`: Fixed `lore lock release` keeping the locks on the files you name where one of them
  has no lock, against a server that doesn't serve causal locks. The server releases every named
  lock you hold, and the command lists those files. It said that no lock exists, and exited with 0,
  while the locks stayed held. A server with the `local` lock store released the files named before
  the one without a lock, and said the same. This needs the server updated.
- `lore-server`: Fixed a release of named files that fails because another user holds one of the
  locks releasing some of the others, on a server with the `local` lock store that doesn't serve
  causal locks. It releases none of the files in that request.
- `lore-server`: Fixed `lore lock acquire`, refused as another user holds one of the files, keeping
  some of the locks it took where the same user released one of them meanwhile, on a server with the
  `local` lock store that doesn't serve causal locks. It gives back every lock it took.
- `lore-server`: Fixed a release by a repository `Owner` or `Admin` listing files without a lock as
  released, on a server with the `aws` lock store that doesn't serve causal locks.
