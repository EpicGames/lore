---
type: fix
---

- `lore-client`: Fixed `lore lock acquire`, through the original lock service, releasing locks the
  caller held before it when one of its batches failed. It releases only the locks its other batches
  took. Where that release fails, the command still fails with the failure that stopped it, as
  cancelled after a cancel, and reports each lock it couldn't release as not acquired, as unknown,
  since it may remain held.
