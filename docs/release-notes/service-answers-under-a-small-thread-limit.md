---
type: fix
---

- `lore`: Fixed a Lore service started under a small `LORE_MAX_THREADS`, such as 14 or less on a
  machine with 44 processors, never answering: no command relayed to it returned, and neither did
  `lore service status` or `lore service stop`. A running service runs one thread that the limit
  doesn't count.
