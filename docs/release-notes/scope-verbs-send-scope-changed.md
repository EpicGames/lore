---
type: feature
---

- `lore-server`: each scope create, restore, rename, archive and purge that succeeds sends a
  `ScopeChanged` notification naming the scope's ID and the verb before it answers, a repeat that
  finds the scope already in that state included. A refused or failed verb sends none, and a purge
  that archived a live scope and then was refused or failed sends the archive's.
