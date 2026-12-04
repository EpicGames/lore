---
type: breaking
---

- `lore-server`: A repository or branch metadata write, or a branch push of a revision, whose
  metadata holds a key more than once is refused with `invalid_argument` and changes nothing.
  Lore writes such metadata only by carrying over stored metadata that already holds a key more
  than once, as a merge does with the metadata it inherits from its source revision.
- `lore`: `lore push`, `lore branch merge into` and `lore revision restore` refuse to upload a
  revision whose metadata holds a key more than once, with an invalid-arguments error.
- `lore-server`: Stored metadata that already holds a key more than once reads as before: a
  lookup of the key takes its first entry. A metadata write that keeps the key held more than
  once is refused, so `lore repository metadata set` or `lore branch metadata set` of any key on
  that repository or branch fails until the key is cleared. Clear a custom key held twice with
  `lore repository metadata clear` or `lore branch metadata clear`, which removes every entry of
  the key. A built-in key held twice can't be changed through Lore.
