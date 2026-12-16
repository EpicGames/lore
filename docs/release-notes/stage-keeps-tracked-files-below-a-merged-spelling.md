---
type: fix
---

- `lore-revision`: Fixed `lore stage`, and its dry run, occasionally staging the deletion of a
  tracked file held below another spelling of its directory, when two or more targets below the
  directory's tracked spelling were staged together and the case option merged the two spellings.
