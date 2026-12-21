---
type: improvement
---

- `lore-storage`: Commands that write to a new local store, such as `lore clone` and the commands
  that follow it, write its index faster. With `--fast-flush`, a store's first index writes go in
  place, as its later ones do: if the process stops while one is being written, the store drops
  the entries that file held.
